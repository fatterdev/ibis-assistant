//! Flat JSON configuration shared by every runtime mode (personal/plugin/server).
//!
//! Mirrors `internal/config : defaults → file → env
//! overrides, plugin isolation, and service-mode path finalization.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::health::{HealthAdviceMode, Severity};

pub const DEFAULT_DB_DATA_PATH: &str = "db";
pub const DEFAULT_LOGS_ROOT: &str = "./logs";
pub const DEFAULT_DB_URL: &str = "ws://localhost:8000/rpc";
pub const DEFAULT_LOOPBACK_DB_URL: &str = "ws://127.0.0.1:8000/rpc";
pub const DEFAULT_PLUGIN_DB_URL: &str = "ws://127.0.0.1:18000/rpc";
pub const DEFAULT_PLUGIN_LOG_FILE: &str = "plugin.log";

/// WQ-8: authoritative default embedding dimension (`ai.embedding.dimensions`
/// and `EndpointConfig::effective_dimensions`). Kept in sync with
/// `ibis_db::schema::EMBEDDING_DIMENSION`; the dimension becomes config-driven
/// in a later stage.
pub const DEFAULT_EMBEDDING_DIMENSIONS: usize = 768;

// WQ-10 T0.2 — runtime topology values (`db.*`, `runtime.*`). Additive and
// default-off: `db.mode=embedded` and `runtime.role=all` describe today's
// behavior. T0.1 falsified H1 (two-client `memory_add` transaction conflicts),
// so T1.1 (remote gating) is resized/dropped and nothing reads these values
// yet; they exist so a later task can gate on them without a config break.
/// `db.mode`: the current embedded sidecar (default).
pub const DB_MODE_EMBEDDED: &str = "embedded";
/// `db.mode`: an externally managed SurrealDB (inert until T1.1).
pub const DB_MODE_REMOTE: &str = "remote";
/// `runtime.role`: current behavior, every surface and every duty.
pub const RUNTIME_ROLE_ALL: &str = "all";
/// `runtime.role`: MCP/query surface only.
pub const RUNTIME_ROLE_MCP: &str = "mcp";
/// `runtime.role`: log ingestion only (WQ-11 hand-off).
pub const RUNTIME_ROLE_INGEST: &str = "ingest";
/// `runtime.role`: background duties only.
pub const RUNTIME_ROLE_WORKER: &str = "worker";
/// `runtime.role`: opt-in capabilities/affinity negotiation.
pub const RUNTIME_ROLE_AUTO: &str = "auto";
/// The six `runtime.worker.duties` names, in spec §3.4 order.
pub const RUNTIME_DUTIES: [&str; 6] = [
    "consolidation",
    "notifications",
    "polling",
    "batch",
    "indexing",
    "health",
];
/// The `runtime.auto.capabilities` names.
pub const RUNTIME_CAPABILITIES: [&str; 3] = ["mcp", "worker", "ingest"];
/// `runtime.leases.lease_secs` default (WQ-10 T1.2/T2.1).
pub const RUNTIME_LEASE_SECS_DEFAULT: u64 = 30;
/// `runtime.leases.heartbeat_secs` default (lease/3, like E16).
pub const RUNTIME_LEASE_HEARTBEAT_DEFAULT: u64 = 10;
/// E16-compatible lease clamp (seconds).
pub const RUNTIME_LEASE_SECS_MIN: u64 = 10;
/// E16-compatible lease clamp (seconds).
pub const RUNTIME_LEASE_SECS_MAX: u64 = 600;

// WQ-11 T0.2 — additive log-ingestion values. `sync`/`direct`/`daily` keep
// today's behavior; version-aware enrichment, review, spool and stream bounds
// are inert until the corresponding task reads them.
/// `log_ingestion.http.mode`: the legacy synchronous upload path (default).
pub const LOG_HTTP_MODE_SYNC: &str = "sync";
/// `log_ingestion.http.mode`: accepted batch/stream endpoints (inert until T1.1).
pub const LOG_HTTP_MODE_ASYNC: &str = "async";
/// `log_ingestion.spool.mode`: no spool, direct write (default).
pub const LOG_SPOOL_MODE_DIRECT: &str = "direct";
/// `log_ingestion.spool.mode`: write `.ready` batches for a single writer.
pub const LOG_SPOOL_MODE_SPOOL: &str = "spool";
/// `log_ingestion.spool.rotate`: rotate the active log by date (default).
pub const LOG_SPOOL_ROTATE_DAILY: &str = "daily";
/// `log_ingestion.spool.rotate`: rotate the active log by size.
pub const LOG_SPOOL_ROTATE_SIZE: &str = "size";
/// `log_ingestion.spool.rotate`: never rotate.
pub const LOG_SPOOL_ROTATE_OFF: &str = "off";

/// A secret value that never appears in `Debug` output.
///
/// WQ-8 (contracts §2.2): endpoint `api_key` values and `headers` values are
/// wrapped so the derived `Debug` on [`EndpointConfig`] and [`Config`] prints
/// `"***"` instead of the secret. Serde is transparent, so the on-disk JSON
/// shape stays a plain string; the settings API masks the value separately.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Redacted<T>(T);

impl<T> Redacted<T> {
    /// Wraps a secret value.
    pub fn new(value: T) -> Self {
        Redacted(value)
    }

    /// Borrows the underlying value (callers must not log it).
    pub fn get(&self) -> &T {
        &self.0
    }

    /// Unwraps the secret.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T: Default> Default for Redacted<T> {
    fn default() -> Self {
        Redacted(T::default())
    }
}

impl<T> From<T> for Redacted<T> {
    fn from(value: T) -> Self {
        Redacted(value)
    }
}

impl<T> std::ops::Deref for Redacted<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> AsRef<T> for Redacted<T> {
    fn as_ref(&self) -> &T {
        &self.0
    }
}

impl<T> std::fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"***\"")
    }
}

/// `skip_serializing_if` helper: an empty secret is omitted from the JSON.
fn redacted_str_is_empty(value: &Redacted<String>) -> bool {
    value.get().is_empty()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryConfig {
    #[serde(rename = "projection_enabled")]
    pub projection_enabled: bool,
    #[serde(rename = "git_store")]
    pub git_store: GitStoreConfig,
    /// Per-kind `details` enforcement (C7): `warn` (default) accepts partial
    /// details with a warning, `strict` rejects writes missing the kind's
    /// required keys. Unknown values resolve to warn with a warning.
    #[serde(rename = "schema_enforcement")]
    pub schema_enforcement: String,
    /// Memory dynamics (WQ-9): surprise-gated ingestion, fast weights,
    /// momentum, decay and promotion. The master flag is **on** with
    /// `mode=shadow` since WQ-12 T0.1; every subsystem stays off, so the
    /// ranking is unchanged. The raw values are clamped/warned in
    /// `ibis_search::memory::dynamics::DynamicsSettings`, so a malformed
    /// block never fails the boot.
    #[serde(rename = "dynamics")]
    pub dynamics: MemoryDynamicsConfig,
    /// Automatic session capture (WQ-12): the transcript→digest contract,
    /// redaction and retention. The block is optional; the raw values are
    /// clamped/warned in `ibis_search::memory::capture_policy::CapturePolicy`
    /// and never fail the boot. `mode` ships **off** until the T2.1 eval gate
    /// flips it to `hybrid` (spec §13 staging).
    #[serde(rename = "capture")]
    pub capture: MemoryCaptureConfig,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        MemoryConfig {
            projection_enabled: false,
            git_store: GitStoreConfig::default(),
            schema_enforcement: "warn".to_string(),
            dynamics: MemoryDynamicsConfig::default(),
            capture: MemoryCaptureConfig::default(),
        }
    }
}

/// WQ-12 T0.1 — automatic session-capture contract (`memory.capture`).
///
/// This block is the *contract* shared by the CLI capture path, the harness
/// readers and the extraction branch; it deliberately contains no harness
/// logic. The effective values are resolved by
/// `ibis_search::memory::capture_policy::CapturePolicy` (clamp + canonical
/// signal whitelist + warning, never a boot failure).
///
/// Default: `hybrid` (the T2.1 eval gate is green: replay + live
/// `deepseek-ai/DeepSeek-V4.1-Flash-1017` runs pass precision/noise/secret/token
/// gates). `mode=off` disables every capture path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryCaptureConfig {
    /// `full` | `hybrid` | `signals` | `off`. Unknown values resolve to `off`
    /// with a warning: a typo must never enable capture.
    pub mode: String,
    /// Hard cap on the bounded digest handed to the extractor.
    #[serde(rename = "max_delta_chars")]
    pub max_delta_chars: usize,
    /// Maximum transcript turns kept in one digest.
    #[serde(rename = "max_turns")]
    pub max_turns: u32,
    /// Retention of non-distilled `session_delta` observations (days).
    #[serde(rename = "retention_days")]
    pub retention_days: u64,
    /// Redact secrets before the digest is written. Default on; the redaction
    /// contract lives in `ibis_search::memory::redaction`.
    pub redact: bool,
    /// Versioned capture policy id (`capture_policy.v1`). Bump it when the
    /// keyword/signal semantics change so stored digests stay interpretable.
    #[serde(rename = "policy_version")]
    pub policy_version: String,
    /// Fast-path thresholds and the signal whitelist. In `full`/`hybrid` the
    /// fast path only chooses priority; it never skips the digest.
    #[serde(rename = "fast_path")]
    pub fast_path: MemoryCaptureFastPathConfig,
    /// Multilingual durable-work keywords used as fast-path hints (never a
    /// gate in `full`/`hybrid`).
    pub keywords: Vec<String>,
}

impl Default for MemoryCaptureConfig {
    fn default() -> Self {
        MemoryCaptureConfig {
            // T2.1: the eval gate is green; the product default is hybrid.
            mode: "hybrid".to_string(),
            max_delta_chars: 16_000,
            max_turns: 12,
            retention_days: 14,
            redact: true,
            policy_version: "capture_policy.v1".to_string(),
            fast_path: MemoryCaptureFastPathConfig::default(),
            keywords: default_capture_keywords(),
        }
    }
}

/// Fast-path thresholds and signal whitelist (`memory.capture.fast_path`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryCaptureFastPathConfig {
    /// Minimum files changed for a threshold hit (`0` disables this arm).
    #[serde(rename = "min_files_changed")]
    pub min_files_changed: u32,
    /// Minimum tool calls for a threshold hit (`0` disables this arm).
    #[serde(rename = "min_tool_calls")]
    pub min_tool_calls: u32,
    /// Require a completed (non-aborted) turn before the fast path fires.
    pub require_completed: bool,
    /// Canonical signal names (see `capture_policy`); unknown names are
    /// dropped with a warning at resolution.
    pub signals: Vec<String>,
}

impl Default for MemoryCaptureFastPathConfig {
    fn default() -> Self {
        MemoryCaptureFastPathConfig {
            min_files_changed: 1,
            min_tool_calls: 2,
            require_completed: true,
            signals: default_capture_signals(),
        }
    }
}

/// Multilingual durable-work keywords (spec §11). They are hints, not a gate:
/// `hybrid` captures every stop even when no keyword matches.
pub fn default_capture_keywords() -> Vec<String> {
    [
        "remember",
        "decision",
        "rule",
        "constraint",
        "never",
        "always",
        "from now on",
        "ricorda",
        "decisione",
        "regola",
        "vincolo",
        "mai",
        "sempre",
        "da ora in poi",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Canonical fast-path signal names (`capture_policy.v1`).
pub fn default_capture_signals() -> Vec<String> {
    [
        "file_edit",
        "test_run",
        "build",
        "commit",
        "pr",
        "config_change",
        "dependency_change",
        "schema_migration",
        "user_correction",
        "explicit_intent",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Memory-dynamics feature flag and tuning (`memory.dynamics`, WQ-9 T0.2).
///
/// The block is optional: a config without it loads these defaults. The
/// master flag is **on** with `mode=shadow` since WQ-12 T0.1, while every
/// subsystem stays off, so the pre-WQ-9 ranking is byte-for-byte unchanged.
/// `mode` is `off` | `shadow` | `enforce`; `shadow` computes signals and logs
/// them under the `dynamics_shadow` tracing target without touching ranking
/// or the database.
///
/// Rollout is per subsystem (`ingest`, `retrieval`, `promotion`,
/// `decay_sweep`): enabling the master flag alone changes nothing.
///
/// Deviation from the WQ-9 spec §2.4.2 JSON sketch: the sketch declares the
/// `promotion` key twice (subsystem switch and invariance criteria). JSON
/// object keys must be unique, so the switch is merged into the promotion
/// block (`promotion.enabled`) and lives next to the criteria it gates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsConfig {
    /// Master feature flag; `false` makes every dynamics method a no-op.
    pub enabled: bool,
    /// `off` | `shadow` (default) | `enforce`. Unknown values resolve to
    /// shadow with a warning.
    pub mode: String,
    /// Ingestion hook (surprise computation, reflection queue).
    pub ingest: MemoryDynamicsSubsystemConfig,
    /// Retrieval-time dynamic score (effective weight, momentum, spreading).
    pub retrieval: MemoryDynamicsSubsystemConfig,
    /// Tier promotion by invariance (subsystem switch + criteria).
    pub promotion: MemoryDynamicsPromotionConfig,
    /// Daily decay sweep.
    pub decay_sweep: MemoryDynamicsSubsystemConfig,
    /// Multi-slot associative fast weights (K slots, Delta Rule).
    pub fast_weights: MemoryDynamicsFastWeightsConfig,
    /// Surprise combination weights and the dynamic threshold.
    pub surprise: MemoryDynamicsSurpriseConfig,
    /// Directional momentum and the leaky integrator.
    pub momentum: MemoryDynamicsMomentumConfig,
    /// Slow-conditioning-fast conflict scaling.
    pub top_down: MemoryDynamicsTopDownConfig,
    /// Tripartite (glial) synaptic plasticity on epistemic edges.
    pub synapse: MemoryDynamicsSynapseConfig,
    /// Decay of `memory`/`reasoning` nodes (never AST/structural edges).
    pub decay: MemoryDynamicsDecayConfig,
    /// In-memory access/synapse buffer.
    pub buffer: MemoryDynamicsBufferConfig,
    /// `memory_access` log retention and top-hit capture.
    pub access_log: MemoryDynamicsAccessLogConfig,
    /// Reflection task cooldown and per-project cap.
    pub reflection: MemoryDynamicsReflectionConfig,
    /// MCP payload token budgets.
    pub payload_budget: MemoryDynamicsPayloadBudgetConfig,
}

impl Default for MemoryDynamicsConfig {
    fn default() -> Self {
        MemoryDynamicsConfig {
            // WQ-12 T0.1: the shadow rollout is the product default. Every
            // subsystem below stays off, so the master flag alone is inert.
            enabled: true,
            mode: "shadow".to_string(),
            ingest: MemoryDynamicsSubsystemConfig::default(),
            retrieval: MemoryDynamicsSubsystemConfig::default(),
            promotion: MemoryDynamicsPromotionConfig::default(),
            decay_sweep: MemoryDynamicsSubsystemConfig::default(),
            fast_weights: MemoryDynamicsFastWeightsConfig::default(),
            surprise: MemoryDynamicsSurpriseConfig::default(),
            momentum: MemoryDynamicsMomentumConfig::default(),
            top_down: MemoryDynamicsTopDownConfig::default(),
            synapse: MemoryDynamicsSynapseConfig::default(),
            decay: MemoryDynamicsDecayConfig::default(),
            buffer: MemoryDynamicsBufferConfig::default(),
            access_log: MemoryDynamicsAccessLogConfig::default(),
            reflection: MemoryDynamicsReflectionConfig::default(),
            payload_budget: MemoryDynamicsPayloadBudgetConfig::default(),
        }
    }
}

/// Per-subsystem dynamics switch (`memory.dynamics.<subsystem>.enabled`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsSubsystemConfig {
    pub enabled: bool,
}

/// Fast-weight slots (`memory.dynamics.fast_weights`, spec §2.3.2).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsFastWeightsConfig {
    /// Number of associative slots K (clamped `[1, 256]`; default 16).
    pub slots: u32,
    /// Softmax temperature over slot similarities (clamped `[0.01, 10]`).
    pub tau_attn: f64,
    /// Delta-Rule step for the attended slots (clamped `[0, 1]`).
    pub eta_slot: f64,
    /// Momentum term of the slot update (clamped `[0, 1]`).
    pub mu_slot: f64,
    /// New-slot allocation threshold (clamped `[0, 1]`).
    pub alloc_threshold: f64,
    /// Slot-weight EMA decay (clamped `[0, 1]`).
    pub gamma_slot: f64,
}

impl Default for MemoryDynamicsFastWeightsConfig {
    fn default() -> Self {
        MemoryDynamicsFastWeightsConfig {
            slots: 16,
            tau_attn: 0.15,
            eta_slot: 0.10,
            mu_slot: 0.05,
            alloc_threshold: 0.65,
            gamma_slot: 0.90,
        }
    }
}

/// Surprise combination and dynamic threshold (`memory.dynamics.surprise`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsSurpriseConfig {
    pub semantic_weight: f64,
    pub structural_weight: f64,
    pub ticket_weight: f64,
    /// Lower bound of the Welford threshold (clamped `[0, 1]`).
    pub theta_min: f64,
    /// Upper bound of the Welford threshold (clamped `[0, 1]`, >= `theta_min`).
    pub theta_max: f64,
    /// Standard-deviation multiplier (clamped `[0, 10]`).
    pub theta_k: f64,
    /// Threshold before the cluster has enough events (clamped `[0, 1]`).
    pub cold_start_threshold: f64,
    /// Events required before the Welford threshold is used (clamped `[2, 1000]`).
    pub min_members_for_dynamic_threshold: u32,
}

impl Default for MemoryDynamicsSurpriseConfig {
    fn default() -> Self {
        MemoryDynamicsSurpriseConfig {
            semantic_weight: 0.55,
            structural_weight: 0.30,
            ticket_weight: 0.15,
            theta_min: 0.45,
            theta_max: 0.85,
            theta_k: 1.5,
            cold_start_threshold: 0.55,
            min_members_for_dynamic_threshold: 8,
        }
    }
}

/// Directional momentum (`memory.dynamics.momentum`, spec §2.3.4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsMomentumConfig {
    pub gamma_event: f64,
    pub beta0: f64,
    /// Fast timescale in seconds (default 6 h).
    pub tau_fast_secs: u64,
    /// Medium timescale in seconds (default 3 d).
    pub tau_medium_secs: u64,
    /// Slow timescale in seconds (default 30 d).
    pub tau_slow_secs: u64,
    /// BFS propagation depth (clamped `[0, 8]`).
    pub propagation_depth: u32,
    /// BFS propagation node cap (clamped `[1, 1000]`).
    pub propagation_max_nodes: u32,
    pub propagation_gamma: f64,
    pub reflection_momentum_threshold: f64,
    pub reflection_hard_threshold: f64,
    pub reflection_extreme_threshold: f64,
}

impl Default for MemoryDynamicsMomentumConfig {
    fn default() -> Self {
        MemoryDynamicsMomentumConfig {
            gamma_event: 0.75,
            beta0: 0.45,
            tau_fast_secs: 21_600,
            tau_medium_secs: 259_200,
            tau_slow_secs: 2_592_000,
            propagation_depth: 2,
            propagation_max_nodes: 20,
            propagation_gamma: 0.5,
            reflection_momentum_threshold: 0.65,
            reflection_hard_threshold: 0.75,
            reflection_extreme_threshold: 0.90,
        }
    }
}

/// Slow-conditioning-fast conflict scale (`memory.dynamics.top_down`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsTopDownConfig {
    pub kappa: f64,
}

impl Default for MemoryDynamicsTopDownConfig {
    fn default() -> Self {
        MemoryDynamicsTopDownConfig { kappa: 0.8 }
    }
}

/// Tripartite synapse (`memory.dynamics.synapse`, spec §2.3.5).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsSynapseConfig {
    pub lambda_base: f64,
    pub lambda_g: f64,
    pub glial_boost_distinct_session: f64,
    pub glial_boost_same_session: f64,
    pub w_min: f64,
    pub w_max: f64,
}

impl Default for MemoryDynamicsSynapseConfig {
    fn default() -> Self {
        MemoryDynamicsSynapseConfig {
            lambda_base: 0.02,
            lambda_g: 0.002,
            glial_boost_distinct_session: 0.25,
            glial_boost_same_session: 0.05,
            w_min: 0.05,
            w_max: 2.0,
        }
    }
}

/// Decay of memory/reasoning nodes (`memory.dynamics.decay`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsDecayConfig {
    pub default_rate: f64,
    pub access_boost: f64,
    pub structural_changed_factor: f64,
    pub structural_deleted_factor: f64,
    pub structural_unknown_factor: f64,
    pub min_weight: f64,
    pub tier_floor: MemoryDynamicsTierFloorConfig,
}

impl Default for MemoryDynamicsDecayConfig {
    fn default() -> Self {
        MemoryDynamicsDecayConfig {
            default_rate: 0.02,
            access_boost: 0.15,
            structural_changed_factor: 0.25,
            structural_deleted_factor: 0.0,
            structural_unknown_factor: 0.75,
            min_weight: 0.15,
            tier_floor: MemoryDynamicsTierFloorConfig::default(),
        }
    }
}

/// Per-tier decay floors (`memory.dynamics.decay.tier_floor`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsTierFloorConfig {
    pub fast: f64,
    pub medium: f64,
    pub slow: f64,
}

impl Default for MemoryDynamicsTierFloorConfig {
    fn default() -> Self {
        MemoryDynamicsTierFloorConfig {
            fast: 0.05,
            medium: 0.20,
            slow: 0.60,
        }
    }
}

/// Promotion by invariance (`memory.dynamics.promotion`, spec §2.3.5).
///
/// Holds the subsystem switch (`enabled`) because the spec sketch declares
/// `promotion` twice; JSON keys are unique, so the switch is merged here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsPromotionConfig {
    /// Promotion subsystem switch.
    pub enabled: bool,
    pub min_sessions: u32,
    pub min_anchors: u32,
    pub min_access_count: u32,
    pub min_glial_trace: f64,
    pub min_confidence: f64,
    pub residual_surprise_max: f64,
    pub residual_gamma: f64,
    /// Weekly slow pass interval (clamped `[60, 31_536_000]`).
    pub slow_pass_interval_secs: u64,
}

impl Default for MemoryDynamicsPromotionConfig {
    fn default() -> Self {
        MemoryDynamicsPromotionConfig {
            enabled: false,
            min_sessions: 2,
            min_anchors: 2,
            min_access_count: 4,
            min_glial_trace: 0.50,
            min_confidence: 0.75,
            residual_surprise_max: 0.35,
            residual_gamma: 0.8,
            slow_pass_interval_secs: 604_800,
        }
    }
}

/// In-memory access/synapse buffer (`memory.dynamics.buffer`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsBufferConfig {
    /// Flush cadence in seconds (clamped `[1, 3600]`).
    pub flush_interval_secs: u64,
    /// Flush entry cap (clamped `[1, 100_000]`).
    pub flush_entries: u32,
}

impl Default for MemoryDynamicsBufferConfig {
    fn default() -> Self {
        MemoryDynamicsBufferConfig {
            flush_interval_secs: 2,
            flush_entries: 256,
        }
    }
}

/// `memory_access` log retention (`memory.dynamics.access_log`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsAccessLogConfig {
    pub enabled: bool,
    /// Top hits captured per search (clamped `[0, 1000]`).
    pub top_hits: u32,
    /// Retention in days (clamped `[1, 3650]`).
    pub retention_days: u32,
}

impl Default for MemoryDynamicsAccessLogConfig {
    fn default() -> Self {
        MemoryDynamicsAccessLogConfig {
            enabled: true,
            top_hits: 3,
            retention_days: 90,
        }
    }
}

/// Reflection task scheduling (`memory.dynamics.reflection`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsReflectionConfig {
    /// Per-cluster cooldown in seconds (clamped `[0, 86400]`).
    pub cooldown_secs: u64,
    /// Open tasks per project (clamped `[0, 1000]`).
    pub max_tasks_per_project: u32,
}

impl Default for MemoryDynamicsReflectionConfig {
    fn default() -> Self {
        MemoryDynamicsReflectionConfig {
            cooldown_secs: 600,
            max_tasks_per_project: 5,
        }
    }
}

/// MCP payload token budgets (`memory.dynamics.payload_budget`, spec §2.4.1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryDynamicsPayloadBudgetConfig {
    pub session_context_max_tokens: u32,
    pub memory_search_max_tokens: u32,
    pub memory_expand_max_tokens: u32,
    /// WQ-9 T4.2 residual 1: cap for the fixed session sections (working
    /// state, rules, recent failures). Independent from the semantic
    /// `session_context_max_tokens`; `mode=enforce` only.
    pub fixed_sections_max_tokens: u32,
}

impl Default for MemoryDynamicsPayloadBudgetConfig {
    fn default() -> Self {
        MemoryDynamicsPayloadBudgetConfig {
            session_context_max_tokens: 4000,
            memory_search_max_tokens: 2000,
            memory_expand_max_tokens: 4000,
            fixed_sections_max_tokens: 1500,
        }
    }
}

/// Governs the git-tree claim store (`.ibis/claims/`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GitStoreConfig {
    /// Personal-claims policy: `db_only` (default on team/server) | `stub`
    /// (default in personal mode) | `in_repo`. Empty resolves by runtime mode.
    #[serde(rename = "personal_claims")]
    pub personal_claims: String,
}

/// Kill-switches for the git-indexed world state. Defaults keep the optional
/// layers enabled — the flags are operator escape hatches, not feature toggles.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorldStateConfig {
    /// Turns off the hot-ref code byte cache (`file_at_commit`).
    #[serde(rename = "code_cache_disabled")]
    pub code_cache_disabled: bool,
}

/// Retrieval knobs (`search.*`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SearchConfig {
    /// Channel fusion for `ask_project`: `additive` (legacy default) |
    /// `rrf` (Reciprocal Rank Fusion, A2). Unknown values resolve to
    /// additive with a warning.
    #[serde(rename = "fusion")]
    pub fusion: String,
    /// Candidate window (WQ-7): per-channel fetch size above the final 15-hit
    /// cut, shared by the temporal rescore and the future A3 reranker.
    #[serde(rename = "candidates")]
    pub candidates: u32,
    /// Query expansion (A4): `off` | `symbol_variant` (default). The variant
    /// embedding fires only when linked symbols resolve (zero cost otherwise).
    /// Unknown values resolve to symbol_variant with a warning.
    #[serde(rename = "query_expansion")]
    pub query_expansion: String,
    /// Post-fusion reranker (A3): `off` (default) | `local` (one local-first
    /// scoring pass over the top candidate-window hits, `bulk_local` hint).
    /// Unknown values resolve to off with a warning.
    #[serde(rename = "rerank")]
    pub rerank: String,
    /// Agentic ReAct loop brakes (E14): `search.agentic.*` — max steps,
    /// token budget, repeated-search cap and the citation completion check.
    /// Raw values are clamped/warned in
    /// `ibis_search::agentic::AgenticSettings`.
    #[serde(rename = "agentic")]
    pub agentic: AgenticConfig,
}

impl Default for SearchConfig {
    fn default() -> Self {
        SearchConfig {
            fusion: "additive".to_string(),
            candidates: 50,
            query_expansion: "symbol_variant".to_string(),
            rerank: "off".to_string(),
            agentic: AgenticConfig::default(),
        }
    }
}

/// Agentic loop knobs (`search.agentic`, E14). Retrocompatible: a config
/// without the block loads the defaults; unknown keys are ignored. The
/// resolution (clamp + warn) lives in `ibis_search::agentic::AgenticSettings`,
/// so these raw values never fail the boot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgenticConfig {
    /// Hard cap on `generate_content` calls per ask (clamped to [1, 10];
    /// default 5 — the historical `AGENTIC_MAX_STEPS`).
    #[serde(rename = "max_steps")]
    pub max_steps: u32,
    /// Raw-token budget per ask: `0` = brake off; positive values are
    /// clamped to [4000, 500000] (default 120000 — the observed worst case
    /// of 5 steps is ~110–140k cumulative tokens).
    #[serde(rename = "token_budget")]
    pub token_budget: u32,
    /// Maximum consecutive executions of the same normalized query
    /// (clamped to [1, 5]; default 2). The brake is not disableable: the
    /// next repetition gets a nudge, the one after stops the loop.
    #[serde(rename = "max_repeated_searches")]
    pub max_repeated_searches: u32,
    /// Citation-based completion check: `off` | `warn` (default) | `enforce`.
    /// Unknown/empty values resolve to `warn`.
    #[serde(rename = "completion_check")]
    pub completion_check: String,
    /// Coverage threshold (base-1000 rounded) used by `enforce` and logged
    /// by `warn` (clamped to [0.0, 1.0]; default 0.60).
    #[serde(rename = "completion_min_coverage")]
    pub completion_min_coverage: f64,
}

impl Default for AgenticConfig {
    fn default() -> Self {
        AgenticConfig {
            max_steps: 5,
            token_budget: 120_000,
            max_repeated_searches: 2,
            completion_check: "warn".to_string(),
            completion_min_coverage: 0.60,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProjectConfig {
    pub name: String,
    /// WQ-10 T2.3: stable semantic key (`host/org/repo`, explicit override, or
    /// the legacy display name). Empty = not resolved yet; the boot identity
    /// resolver fills it. Additive: old configs keep the legacy name identity.
    #[serde(default)]
    pub key: String,
    #[serde(rename = "working_repo_path")]
    pub working_repo_path: String,
    pub url: String,
    pub branch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SMTPConfig {
    pub enabled: bool,
    pub host: String,
    pub port: i64,
    pub user: String,
    pub password: String,
    pub from: String,
    pub to: String,
    /// ssl_tls, starttls, none
    pub encryption: String,
    #[serde(rename = "aggregation_window")]
    pub aggregation_window: String,
    #[serde(rename = "emergency_severity_threshold")]
    pub emergency_severity_threshold: i64,
}

/// `log_ingestion` (WQ-11). The HTTP surface and the polling sources are the
/// pre-WQ-11 keys; the `spool`, `stream`, `version_aware`, `review`, `naming`
/// and `sink` blocks are additive WQ-11 T0.2 keys. Every new block is optional
/// and defaults to today's behavior: `http.mode=sync` keeps the legacy
/// `/api/v1/logs/upload` path, `spool.mode=direct` writes no spool, version
/// awareness and review stay off, naming templates stay empty and the sink
/// timeout is inert until the corresponding task reads it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogIngestionConfig {
    pub http: HTTPIngestionConfig,
    pub polling: Vec<PollingSource>,
    /// WQ-11 T0.2: spool writer (`direct` default = no spool).
    pub spool: LogSpoolConfig,
    /// WQ-11 T0.2: async ingestion bounds (`/ingest`, `/stream`).
    pub stream: LogStreamConfig,
    /// WQ-11 T0.2: version-aware enrichment (off by default).
    pub version_aware: LogVersionAwareConfig,
    /// WQ-11 T0.2: human review queue for inferred sources (off by default).
    pub review: LogReviewConfig,
    /// WQ-11 T0.2: log-source naming templates (empty by default).
    pub naming: LogNamingConfig,
    /// WQ-11 T0.2: outbound sink knobs (producer contract).
    pub sink: LogSinkConfig,
    /// WQ-11 T1.4: idempotency + notification claim/lease.
    pub coordination: LogCoordinationConfig,
}

/// `log_ingestion.http` (WQ-11 §3.1). `enabled`/`api_key` keep the legacy
/// upload contract; `mode` and `keys` are additive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HTTPIngestionConfig {
    pub enabled: bool,
    #[serde(rename = "api_key")]
    pub api_key: String,
    /// `sync` (default, legacy upload path) | `async` (accepted batch/stream
    /// endpoints; only takes effect once the T1.1 endpoints land). Unknown
    /// values resolve to `sync` with a warning.
    pub mode: String,
    /// Additive per-source keys with a project scope and a per-minute rate
    /// limit (`0` = unlimited). Empty = legacy single `api_key` only.
    pub keys: Vec<LogIngestionKeyConfig>,
}

impl Default for HTTPIngestionConfig {
    fn default() -> Self {
        HTTPIngestionConfig {
            enabled: false,
            api_key: String::new(),
            mode: LOG_HTTP_MODE_SYNC.to_string(),
            keys: Vec::new(),
        }
    }
}

/// One `log_ingestion.http.keys[]` entry (WQ-11 §3.1): a source-scoped API
/// key. `project` binds the key to a project key; `rate_limit` is requests
/// per minute (`0` = unlimited). The key is a [`Redacted`] secret: it never
/// appears in `Debug` output and the Settings API masks it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogIngestionKeyConfig {
    pub key: Redacted<String>,
    pub project: String,
    #[serde(rename = "rate_limit")]
    pub rate_limit: u32,
}

/// `log_ingestion.spool` (WQ-11 §3.3): when the concurrent writer is a
/// problem, the ingest endpoint writes `.ready` batches here instead of
/// appending to the active log. `mode=direct` (default) keeps today's
/// behavior; the remaining knobs are inert until a writer reads them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogSpoolConfig {
    /// `direct` (default) | `spool`. Unknown values resolve to `direct`.
    pub mode: String,
    /// Spool root; empty = `<logs_root>/_spool` resolved at use.
    pub dir: String,
    /// Hard quota for the spool tree (bytes); `0` = unlimited. Default 512 MiB.
    pub quota_bytes: u64,
    /// fsync each spool file before the `.ready` rename (default true).
    pub fsync: bool,
    /// Active-log rotation policy: `daily` (default) | `size` | `off`.
    /// Unknown values resolve to `daily`.
    pub rotate: String,
    /// `rotate=size`: maximum bytes per active log before opening the next
    /// part (default 64 MiB; `0` falls back to the default).
    #[serde(rename = "rotate_max_bytes")]
    pub rotate_max_bytes: u64,
}

/// Default active-log size for `log_ingestion.spool.rotate=size`.
pub const LOG_SPOOL_ROTATE_MAX_BYTES_DEFAULT: u64 = 64 * 1024 * 1024;

impl Default for LogSpoolConfig {
    fn default() -> Self {
        LogSpoolConfig {
            mode: LOG_SPOOL_MODE_DIRECT.to_string(),
            dir: String::new(),
            quota_bytes: 512 * 1024 * 1024,
            fsync: true,
            rotate: LOG_SPOOL_ROTATE_DAILY.to_string(),
            rotate_max_bytes: LOG_SPOOL_ROTATE_MAX_BYTES_DEFAULT,
        }
    }
}

/// `log_ingestion.stream` (WQ-11 §3.1): bounds for the async ingestion
/// endpoints. Defaults are conservative and only apply once those endpoints
/// exist (T1.1); the legacy upload path ignores them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogStreamConfig {
    /// Maximum events accepted per batch (default 1000; `0` = unbounded).
    pub max_batch: u32,
    /// Maximum bytes per NDJSON line (default 64 KiB).
    pub max_line: u64,
    /// Maximum decompressed request body (default 8 MiB).
    pub max_body: u64,
}

impl Default for LogStreamConfig {
    fn default() -> Self {
        LogStreamConfig {
            max_batch: 1000,
            max_line: 64 * 1024,
            max_body: 8 * 1024 * 1024,
        }
    }
}

/// `log_ingestion.version_aware` (WQ-11 §3.5): layered `version_ref`
/// acquisition. Off by default; the deterministic layers stay opt-in until
/// H3 is measured.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogVersionAwareConfig {
    pub enabled: bool,
    /// Layer 5 (spec §3.5): the opt-in data+branch heuristic. Off by default;
    /// the branch is recorded but its commit resolution is T2.3.
    #[serde(rename = "data_heuristic")]
    pub data_heuristic: bool,
}

/// `log_ingestion.review` (WQ-11 §3.7): source-mapping review queue. Off by
/// default — inferred mappings auto-confirm at high confidence only once the
/// task lands; the analysis never blocks on a review.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogReviewConfig {
    pub enabled: bool,
}

/// `log_ingestion.naming` (WQ-11 §3.5 layer 4): path/file templates such as
/// `{project}/{env}/{service}@{branch}-{date}.log`. Empty by default.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogNamingConfig {
    pub templates: Vec<String>,
}

/// `log_ingestion.sink` (WQ-11 §3.8): outbound producer knobs. Only the
/// timeout is a config key in T0.2; batching/retry live in the future crate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogSinkConfig {
    /// HTTP timeout for one sink request (ms). Default 5000.
    #[serde(rename = "timeout_ms")]
    pub timeout_ms: u64,
}

impl Default for LogSinkConfig {
    fn default() -> Self {
        LogSinkConfig { timeout_ms: 5000 }
    }
}

/// `log_ingestion.coordination` (WQ-11 T1.4): duplicate suppression for the
/// async ingest endpoints and the notification claim/lease. Both are on by
/// default (the defects T1.4 closes); setting either to `false` restores the
/// pre-T1.4 behavior without a code rollback.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogCoordinationConfig {
    /// Dedupe `Idempotency-Key` batches through `log_ingest_batch`. A replayed
    /// request returns the stored 202 instead of re-enqueuing/writing the
    /// batch. No-op when the runtime has no DB.
    pub idempotency: bool,
    /// How long a `log_ingest_batch` row is kept before it can be reclaimed.
    /// Clamped to 60 s..=7 days by [`LogCoordinationConfig::resolve`].
    #[serde(rename = "idempotency_ttl_secs")]
    pub idempotency_ttl_secs: u64,
    /// Claim `log_pending_notification` rows before sending the digest, so
    /// two clients never send the same rows twice.
    pub notification_claim: bool,
    /// Claim lease in seconds. Must exceed the SMTP timeout (30 s); clamped to
    /// 30..=3600 by [`LogCoordinationConfig::resolve`].
    #[serde(rename = "notification_claim_lease_secs")]
    pub notification_claim_lease_secs: u64,
}

/// Default `log_ingestion.coordination.idempotency_ttl_secs` (24 h).
pub const LOG_IDEMPOTENCY_TTL_SECS_DEFAULT: u64 = 86_400;
/// Default `log_ingestion.coordination.notification_claim_lease_secs` (120 s).
pub const LOG_NOTIFICATION_CLAIM_LEASE_SECS_DEFAULT: u64 = 120;

impl Default for LogCoordinationConfig {
    fn default() -> Self {
        LogCoordinationConfig {
            idempotency: true,
            idempotency_ttl_secs: LOG_IDEMPOTENCY_TTL_SECS_DEFAULT,
            notification_claim: true,
            notification_claim_lease_secs: LOG_NOTIFICATION_CLAIM_LEASE_SECS_DEFAULT,
        }
    }
}

impl LogCoordinationConfig {
    /// Applies the TTL/lease clamps and returns the effective
    /// `(ttl_secs, lease_secs)` plus one warning per clamped value. A stock
    /// config is unchanged (86400/120).
    pub fn resolve(&self) -> (u64, u64, Vec<String>) {
        let mut warnings = Vec::new();
        let ttl = self.idempotency_ttl_secs.clamp(60, 7 * 86_400);
        if ttl != self.idempotency_ttl_secs {
            warnings.push(format!(
                "log_ingestion.coordination.idempotency_ttl_secs: {} out of range, using {ttl}",
                self.idempotency_ttl_secs
            ));
        }
        let lease = self.notification_claim_lease_secs.clamp(30, 3_600);
        if lease != self.notification_claim_lease_secs {
            warnings.push(format!(
                "log_ingestion.coordination.notification_claim_lease_secs: {} out of range, using {lease}",
                self.notification_claim_lease_secs
            ));
        }
        (ttl, lease, warnings)
    }
}

/// `log_ingestion.http.mode` (WQ-11 §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogHttpMode {
    /// Legacy synchronous upload (`/api/v1/logs/upload`), unchanged.
    Sync,
    /// Accepted batch/stream endpoints (inert until T1.1).
    Async,
}

impl LogHttpMode {
    /// Every mode, in spec order.
    pub const ALL: [LogHttpMode; 2] = [LogHttpMode::Sync, LogHttpMode::Async];

    /// Frozen snake_case value.
    pub fn as_str(self) -> &'static str {
        match self {
            LogHttpMode::Sync => LOG_HTTP_MODE_SYNC,
            LogHttpMode::Async => LOG_HTTP_MODE_ASYNC,
        }
    }

    /// Parses a mode (trimmed, case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            LOG_HTTP_MODE_SYNC => Some(LogHttpMode::Sync),
            LOG_HTTP_MODE_ASYNC => Some(LogHttpMode::Async),
            _ => None,
        }
    }
}

impl HTTPIngestionConfig {
    /// Resolves [`HTTPIngestionConfig::mode`]; unknown values fall back to
    /// `sync` (the legacy path) with one warning.
    pub fn resolve_mode(&self) -> (LogHttpMode, Vec<String>) {
        match LogHttpMode::parse(&self.mode) {
            Some(mode) => (mode, Vec::new()),
            None if self.mode.trim().is_empty() => (LogHttpMode::Sync, Vec::new()),
            None => (
                LogHttpMode::Sync,
                vec![format!(
                    "log_ingestion.http.mode: unknown value {:?}, using \"sync\"",
                    self.mode.trim()
                )],
            ),
        }
    }
}

/// `log_ingestion.spool.mode` (WQ-11 §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSpoolMode {
    /// No spool: today's behavior.
    Direct,
    /// Write `.ready` batches for a single writer.
    Spool,
}

impl LogSpoolMode {
    /// Every mode, in spec order.
    pub const ALL: [LogSpoolMode; 2] = [LogSpoolMode::Direct, LogSpoolMode::Spool];

    /// Frozen snake_case value.
    pub fn as_str(self) -> &'static str {
        match self {
            LogSpoolMode::Direct => LOG_SPOOL_MODE_DIRECT,
            LogSpoolMode::Spool => LOG_SPOOL_MODE_SPOOL,
        }
    }

    /// Parses a mode (trimmed, case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            LOG_SPOOL_MODE_DIRECT => Some(LogSpoolMode::Direct),
            LOG_SPOOL_MODE_SPOOL => Some(LogSpoolMode::Spool),
            _ => None,
        }
    }
}

/// `log_ingestion.spool.rotate` (WQ-11 §3.3): active-log rotation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSpoolRotate {
    /// Rotate by date.
    Daily,
    /// Rotate by size.
    Size,
    /// Never rotate.
    Off,
}

impl LogSpoolRotate {
    /// Every policy, in spec order.
    pub const ALL: [LogSpoolRotate; 3] = [
        LogSpoolRotate::Daily,
        LogSpoolRotate::Size,
        LogSpoolRotate::Off,
    ];

    /// Frozen snake_case value.
    pub fn as_str(self) -> &'static str {
        match self {
            LogSpoolRotate::Daily => LOG_SPOOL_ROTATE_DAILY,
            LogSpoolRotate::Size => LOG_SPOOL_ROTATE_SIZE,
            LogSpoolRotate::Off => LOG_SPOOL_ROTATE_OFF,
        }
    }

    /// Parses a policy (trimmed, case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            LOG_SPOOL_ROTATE_DAILY => Some(LogSpoolRotate::Daily),
            LOG_SPOOL_ROTATE_SIZE => Some(LogSpoolRotate::Size),
            LOG_SPOOL_ROTATE_OFF => Some(LogSpoolRotate::Off),
            _ => None,
        }
    }
}

impl LogSpoolConfig {
    /// Resolves [`LogSpoolConfig::mode`]; unknown values fall back to
    /// `direct` (no spool) with one warning.
    pub fn resolve_mode(&self) -> (LogSpoolMode, Vec<String>) {
        match LogSpoolMode::parse(&self.mode) {
            Some(mode) => (mode, Vec::new()),
            None if self.mode.trim().is_empty() => (LogSpoolMode::Direct, Vec::new()),
            None => (
                LogSpoolMode::Direct,
                vec![format!(
                    "log_ingestion.spool.mode: unknown value {:?}, using \"direct\"",
                    self.mode.trim()
                )],
            ),
        }
    }

    /// Resolves [`LogSpoolConfig::rotate`]; unknown values fall back to
    /// `daily` with one warning.
    pub fn resolve_rotate(&self) -> (LogSpoolRotate, Vec<String>) {
        match LogSpoolRotate::parse(&self.rotate) {
            Some(policy) => (policy, Vec::new()),
            None if self.rotate.trim().is_empty() => (LogSpoolRotate::Daily, Vec::new()),
            None => (
                LogSpoolRotate::Daily,
                vec![format!(
                    "log_ingestion.spool.rotate: unknown value {:?}, using \"daily\"",
                    self.rotate.trim()
                )],
            ),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PollingSource {
    pub name: String,
    pub enabled: bool,
    /// ftp, sftp, smb
    pub protocol: String,
    pub host: String,
    pub port: i64,
    pub user: String,
    pub password: String,
    #[serde(rename = "remote_dir")]
    pub remote_dir: String,
    #[serde(rename = "file_pattern")]
    pub file_pattern: String,
    #[serde(rename = "archive_dir")]
    pub archive_dir: String,
    /// e.g. "15m"
    #[serde(rename = "poll_interval")]
    pub poll_interval: String,
    #[serde(rename = "project_name")]
    pub project_name: String,
    /// Expected base64-encoded public key of the SFTP server. If empty, host
    /// key verification is skipped (InsecureIgnoreHostKey).
    #[serde(rename = "known_host_key")]
    pub known_host_key: String,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeminiKeyConfig {
    pub key: String,
    pub rpm: i64,
    pub tpm: i64,
    pub rpd: i64,
    pub owner: String,
    #[serde(rename = "allow_overage")]
    pub allow_overage: bool,
}

/// WQ-8 (contracts §2.7): key material is redacted in `Debug` output, both in
/// the legacy `clouds.gemini`/`keys` fields and in `EndpointConfig::keys`.
impl std::fmt::Debug for GeminiKeyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiKeyConfig")
            .field("key", &"***")
            .field("rpm", &self.rpm)
            .field("tpm", &self.tpm)
            .field("rpd", &self.rpd)
            .field("owner", &self.owner)
            .field("allow_overage", &self.allow_overage)
            .finish()
    }
}

/// Daemon-side consolidation loop knobs (`ai.consolidation`, F4 §B.5).
///
/// **On by default since WQ-12 T0.1** (spec §0 D3): automatic memory only
/// works when the daemon drains its backlog. The loop still runs only in the
/// daemon (`ibis run` / `ibis serve --team`), never on client surfaces
/// (`mode=stdio` or plugin isolation), so enabling it cannot double-run a
/// pass from an IDE child. Set `enabled=false` to opt out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConsolidationConfig {
    /// Turns the daemon-owned consolidation loop on (CLI `--consolidate`
    /// forces it on regardless of this value).
    pub enabled: bool,
    /// Seconds between consolidation passes (clamped to a 60s minimum).
    #[serde(rename = "interval_secs")]
    pub interval_secs: u64,
    /// Minimum cosine similarity for a consolidation duplicate candidate to
    /// reach the distillation prompt (C9): candidates scoring below it are
    /// dropped before the LLM call. Clamped to [0.0, 1.0] at use.
    ///
    /// This is the **daemon loop** floor. The explicit
    /// `memory_consolidate` tool (the weekly/nightly automation path) uses
    /// [`Self::safe_merge_similarity`] instead, so an unattended pass never
    /// silently merges at the looser loop bar (F6).
    pub dup_similarity_min: f64,
    /// Safe merge bar for the explicit `memory_consolidate` tool and the
    /// weekly/nightly automations (F6). Defaults to `0.90`: the tool applies
    /// this floor unless the caller passes an explicit `similarity_min`
    /// override. The daemon loop keeps [`Self::dup_similarity_min`] (`0.80`),
    /// so raising the global loop floor is never required. Clamped to
    /// [0.0, 1.0] at use.
    pub safe_merge_similarity: f64,
}

impl Default for ConsolidationConfig {
    fn default() -> Self {
        ConsolidationConfig {
            enabled: true,
            interval_secs: 3600,
            // C9: duplicate candidates below this cosine similarity never
            // reach the distillation prompt.
            dup_similarity_min: 0.80,
            // F6: the explicit tool/automation path is stricter than the
            // continuous daemon loop; both are configurable independently.
            safe_merge_similarity: 0.90,
        }
    }
}

/// E16 — durable task store knobs (`tasks`). The values are kept raw here;
/// `ibis_optimization::tasks::TaskPolicy` applies the documented clamps at
/// use (lease [10, 600]s, heartbeat [1, lease/2]s, recoveries [1, 10],
/// retention [1, 365] days).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TasksConfig {
    /// Lease duration in seconds; a dead owner is reclaimable afterwards.
    pub lease_secs: u64,
    /// Heartbeat cadence in seconds (clamped to at least two beats per lease).
    pub heartbeat_secs: u64,
    /// Reclaims after a crash before the task is declared failed.
    pub max_recoveries: u32,
    /// Retention of terminal tasks, pruned at boot.
    pub retention_days: u64,
}

impl Default for TasksConfig {
    fn default() -> Self {
        TasksConfig {
            lease_secs: 30,
            heartbeat_secs: 10,
            max_recoveries: 3,
            retention_days: 30,
        }
    }
}

/// G20 — per-host harness profiles (`harness`). The default profile is the
/// current behavior; an empty `profiles` list changes nothing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HarnessConfig {
    pub default: HarnessProfile,
    /// Ordered precedence: the first `match` hit wins.
    pub profiles: Vec<HarnessProfile>,
}

/// One harness profile. `match` is a list of case-insensitive substrings on
/// `clientInfo.name`; `sampling` is `auto` (default) or `never`;
/// `hidden_tool_groups` names are case-insensitive and must be a subset of the
/// server's `TOOL_GROUPS`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HarnessProfile {
    #[serde(rename = "match")]
    pub match_names: Vec<String>,
    /// Log label; an empty name falls back to the match string / "default".
    pub name: String,
    pub sampling: String,
    pub hidden_tool_groups: Vec<String>,
}

impl Default for HarnessProfile {
    fn default() -> Self {
        HarnessProfile {
            match_names: Vec::new(),
            name: String::new(),
            sampling: "auto".to_string(),
            hidden_tool_groups: Vec::new(),
        }
    }
}

/// Bounded decisions (`ai.decide`, D11): shadow mode is on by default — the
/// consolidation computes the typed `is_noise` decision next to the
/// generative verdict and logs `decide_shadow`, without changing behavior.
/// Activation (routing the decision through `decide()`) is a later phase
/// driven by the shadow agreement data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DecideConfig {
    pub shadow: bool,
}

impl Default for DecideConfig {
    fn default() -> Self {
        DecideConfig { shadow: true }
    }
}

/// D12 — tiered LLM response cache (`ai.response_cache`). v1 is the
/// exact-match tier only: byte-identical prompt + routing identity +
/// invalidation context. Opt-in, best-effort (a missing DB store or a lookup
/// failure degrades to the live provider), never applied to `ask_project`
/// (call sites opt in by setting `GenerationConfig::response_cache`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ResponseCacheConfig {
    /// Master switch. Off by default, like the B6 embedding disk cache.
    pub enabled: bool,
    /// TTL seconds for the boot-time prune (default 7 days).
    pub ttl_secs: u64,
}

impl Default for ResponseCacheConfig {
    fn default() -> Self {
        ResponseCacheConfig {
            enabled: false,
            ttl_secs: 7 * 24 * 60 * 60,
        }
    }
}

/// Derived-observation engine knobs (`ai.observations`, C8).
///
/// **On by default since WQ-12 T0.1** (spec §0 D3): derived observations are
/// part of the automatic-memory loop. `enabled = false` turns off both the
/// ingest hook (`InvalidateOnly`) and the consolidation-pass synthesis
/// (`Full`), and existing derived rows stay inert. Bottoms out in
/// `ibis_search::memory::observations::ObservationSettings::from_config`
/// (clamp + family whitelist; never fails the boot).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ObservationsConfig {
    /// Master switch (both the hook and the pass).
    pub enabled: bool,
    /// Minimum component size (singletons never persist).
    #[serde(rename = "min_cluster_size")]
    pub min_cluster_size: u32,
    /// Components larger than this are dropped, never truncated.
    #[serde(rename = "max_members")]
    pub max_members: u32,
    /// Signature degree above which the signature is excluded (hub defense).
    #[serde(rename = "hub_degree_max")]
    pub hub_degree_max: u32,
    /// Per-repo cluster cap per reconcile pass.
    #[serde(rename = "max_clusters_per_repo")]
    pub max_clusters_per_repo: u32,
    /// Eligible memories examined per pass (Q1 bound).
    #[serde(rename = "max_members_examined")]
    pub max_members_examined: u32,
    /// Scope cap per project pass: `team` + up to `max_scopes - 1` owners.
    #[serde(rename = "max_scopes_per_project")]
    pub max_scopes_per_project: u32,
    /// LLM summaries per pass (the token-spending cap).
    #[serde(rename = "max_llm_summaries_per_pass")]
    pub max_llm_summaries_per_pass: u32,
    /// Family whitelist (`fix_root_cause` | `issue` | `symbol` | `file`);
    /// unknown names are dropped with a warning at resolution.
    pub families: Vec<String>,
    /// D11 shadow measurement of the deterministic accept filters (log-only,
    /// default off; rubric `observation_accept.v1`).
    #[serde(rename = "decide_shadow")]
    pub decide_shadow: bool,
}

impl Default for ObservationsConfig {
    fn default() -> Self {
        ObservationsConfig {
            enabled: true,
            min_cluster_size: 2,
            max_members: 12,
            hub_degree_max: 10,
            max_clusters_per_repo: 25,
            max_members_examined: 500,
            max_scopes_per_project: 8,
            max_llm_summaries_per_pass: 10,
            families: vec![
                "fix_root_cause".to_string(),
                "issue".to_string(),
                "symbol".to_string(),
                "file".to_string(),
            ],
            decide_shadow: false,
        }
    }
}

/// WQ-8 (contracts §2.2): one named entry of the `ai.endpoints` registry.
///
/// HTTP kinds (`openai_chat`, `openai_embed`, `anthropic_messages`, `gemini`,
/// `ollama`) carry `base_url`/auth fields; agent kinds (`claude_code`,
/// `codex`, `opencode`, `muse`, `antigravity`, `pi`) carry a `backend` key
/// into [`AIConfig::agent_backends`] and use the vendor's own auth store.
///
/// Empty strings mean "kind default" for `auth`/`cost`/`origin`; use the
/// `effective_*` helpers instead of reading the raw fields. Validation lives
/// in [`validate_endpoint`] and is pure (no I/O).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EndpointConfig {
    /// `openai_chat` | `openai_embed` | `anthropic_messages` | `gemini` |
    /// `ollama` | `claude_code` | `codex` | `opencode` | `muse` |
    /// `antigravity` | `pi` (see [`EndpointKind`]).
    pub kind: String,
    /// HTTP base URL (including the API prefix, e.g. `.../v1`). Empty for
    /// agent kinds.
    #[serde(rename = "base_url", skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// Inline secret; the preferred alternative is `api_key_env`.
    #[serde(rename = "api_key", skip_serializing_if = "redacted_str_is_empty")]
    pub api_key: Redacted<String>,
    /// Environment variable name holding the secret (never resolved at
    /// serialization time; file `api_key` wins when both are set).
    #[serde(rename = "api_key_env", skip_serializing_if = "String::is_empty")]
    pub api_key_env: String,
    /// `none` | `bearer` | `header` | `query` (empty = kind default).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub auth: String,
    /// Header name for `auth=header`, query parameter name for `auth=query`.
    /// Defaults: header -> `x-api-key`, query -> `key`.
    #[serde(rename = "auth_name", skip_serializing_if = "String::is_empty")]
    pub auth_name: String,
    /// Static extra headers applied before auth (auth wins on collision).
    /// Values may reference `${ENV_NAME}`; expansion happens at provider
    /// construction. Values are redacted in `Debug`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, Redacted<String>>,
    pub models: EndpointModels,
    /// Embedding dimension; authoritative for `openai_embed` (`None` -> 768).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<usize>,
    /// `free` | `subscription` | `paid` (empty -> `paid`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cost: String,
    /// `local` | `cloud` (empty -> `cloud`, or `local` when `base_url` is
    /// loopback).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub origin: String,
    #[serde(rename = "usd_per_mtok_in", skip_serializing_if = "Option::is_none")]
    pub usd_per_mtok_in: Option<f64>,
    #[serde(rename = "usd_per_mtok_out", skip_serializing_if = "Option::is_none")]
    pub usd_per_mtok_out: Option<f64>,
    /// Agent endpoints only: key into `ai.agent_backends` (empty -> `kind`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub backend: String,
    /// Gemini multi-key pool carried by a migrated `gemini` endpoint
    /// (contracts §2.7). The legacy `clouds.gemini.keys` remains the source
    /// for the legacy path; a fully migrated config is self-contained.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<GeminiKeyConfig>,
}

/// WQ-8 (contracts §2.2): model names per role on an endpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EndpointModels {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub chat: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub embed: String,
}

/// WQ-8 (contracts §2.5): per-vendor agent backend settings
/// (`ai.agent_backends`). Built-in keys are fixed; the registry materializes
/// all six in memory with [`AgentBackendConfig::for_key`] defaults.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentBackendConfig {
    /// Explicit opt-in: every built-in backend starts disabled.
    pub enabled: bool,
    /// Vendor CLI name/path (`claude`, `codex`, ...).
    pub binary: String,
    /// Server/harness URL when the vendor exposes one.
    pub url: String,
    /// Start the server/harness lazily when a session needs it (server
    /// vendors only; `opencode` defaults to true).
    #[serde(rename = "auto_start")]
    pub auto_start: bool,
    pub permissions: AgentPermissions,
    pub limits: AgentLimits,
    pub delegation: AgentDelegation,
    /// Default models per role (chat only today).
    pub models: EndpointModels,
}

impl Default for AgentBackendConfig {
    /// The `claude` row of the contracts §2.5 table: disabled, binary
    /// `claude`, no auto-start, reasoning `deny_all`, delegation `ask`.
    fn default() -> Self {
        AgentBackendConfig {
            enabled: false,
            binary: "claude".to_string(),
            url: String::new(),
            auto_start: false,
            permissions: AgentPermissions::default(),
            limits: AgentLimits::default(),
            delegation: AgentDelegation::default(),
            models: EndpointModels::default(),
        }
    }
}

impl AgentBackendConfig {
    /// Per-key defaults from the contracts §2.5 table. Unknown keys get the
    /// generic (claude-row) defaults with `binary` set to the key; validation
    /// rejects them with `unknown_agent_backend`.
    pub fn for_key(key: &str) -> Self {
        let key = key.trim();
        let mut cfg = AgentBackendConfig {
            binary: key.to_string(),
            ..AgentBackendConfig::default()
        };
        if key == "opencode" {
            // `serve` launcher: start it on demand.
            cfg.auto_start = true;
        }
        if key == "antigravity" {
            // The vendor ships as the PyPI `localharness` wheel; keep the
            // config default aligned with `ibis_agents::BackendSettings`.
            cfg.binary = "localharness".to_string();
        }
        if key == "pi" {
            // No approval gate: delegation stays denied unless explicitly
            // sandboxed by the caller (contracts §2.5/§7).
            cfg.permissions.delegation = AgentPermission::DenyAll.as_str().to_string();
        }
        cfg
    }
}

/// WQ-8 (contracts §2.5): tool permission policy per role.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentPermissions {
    /// `deny_all` | `read_only` | `ask` | `allow` (default `deny_all`).
    pub reasoning: String,
    /// `deny_all` | `read_only` | `ask` | `allow` (default `ask`).
    pub delegation: String,
}

impl Default for AgentPermissions {
    fn default() -> Self {
        AgentPermissions {
            reasoning: AgentPermission::DenyAll.as_str().to_string(),
            delegation: AgentPermission::Ask.as_str().to_string(),
        }
    }
}

/// WQ-8 (contracts §2.5): concurrency/timeout caps per agent backend.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentLimits {
    /// Concurrent sessions per vendor (default 2).
    pub max_concurrent_sessions: usize,
    /// Per-session timeout in seconds (default 180).
    pub timeout_secs: u64,
}

impl Default for AgentLimits {
    fn default() -> Self {
        AgentLimits {
            max_concurrent_sessions: 2,
            timeout_secs: 180,
        }
    }
}

/// WQ-8 (contracts §2.5): delegated-run budget (`ai.agent_backends.*.delegation`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentDelegation {
    /// Delegated runs are opt-in (default false).
    pub enabled: bool,
    /// Maximum turns per delegated run (default 40).
    pub max_turns: u32,
    /// Delegated-run timeout in seconds (default 3600).
    pub timeout_secs: u64,
}

impl Default for AgentDelegation {
    fn default() -> Self {
        AgentDelegation {
            enabled: false,
            max_turns: 40,
            timeout_secs: 3600,
        }
    }
}

/// `deserialize_with` for `ai.agent_backends`: overlays each JSON entry on
/// [`AgentBackendConfig::for_key`] so a partial object keeps the per-vendor
/// defaults (serde's `Default` alone would always yield the `claude` row).
fn deserialize_agent_backends<'de, D>(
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
        let cfg = serde_json::from_value(merged).map_err(D::Error::custom)?;
        out.insert(key, cfg);
    }
    Ok(out)
}

/// Recursively overlays `overlay` on `base` (objects merge, other values
/// replace).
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

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AIConfig {
    pub embedding: EmbeddingConfig,
    pub reasoning: ReasoningConfig,
    /// WQ-8: named endpoint registry (`ai.endpoints`). `BTreeMap` keeps
    /// serialization stable. Empty maps are omitted from the JSON; legacy
    /// configs without endpoints keep working through the legacy path.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub endpoints: BTreeMap<String, EndpointConfig>,
    /// WQ-8: per-vendor agent backends (`ai.agent_backends`). Built-in keys
    /// only; the registry materializes all six in memory (see
    /// [`AIConfig::effective_agent_backends`]).
    #[serde(
        rename = "agent_backends",
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_agent_backends"
    )]
    pub agent_backends: BTreeMap<String, AgentBackendConfig>,
    pub consolidation: ConsolidationConfig,
    pub decide: DecideConfig,
    pub response_cache: ResponseCacheConfig,
    pub observations: ObservationsConfig,
}

impl AIConfig {
    /// All six built-in agent backends materialized in memory: per-key
    /// defaults overlaid with the explicit `ai.agent_backends` entries.
    ///
    /// The on-disk map stays empty until the user configures a backend; the
    /// registry and the settings API use this view so every built-in vendor
    /// is always visible.
    pub fn effective_agent_backends(&self) -> BTreeMap<String, AgentBackendConfig> {
        let mut out: BTreeMap<String, AgentBackendConfig> = AGENT_BACKEND_KEYS
            .iter()
            .map(|key| ((*key).to_string(), AgentBackendConfig::for_key(key)))
            .collect();
        for (key, cfg) in &self.agent_backends {
            out.insert(key.clone(), cfg.clone());
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EmbeddingConfig {
    /// Legacy selection: ollama, gemini. Stays readable forever.
    pub provider: String,
    pub model: String,
    pub url: String,
    #[serde(rename = "auto_start")]
    pub auto_start: bool,
    #[serde(rename = "auto_update")]
    pub auto_update: bool,
    /// B6: persistent L2 embedding cache on SurrealDB (opt-in; best-effort —
    /// when off or the DB is absent the provider degrades to the HTTP path).
    #[serde(rename = "disk_cache")]
    pub disk_cache: bool,
    /// B6: TTL seconds for the L2 cache boot-time prune (default 30 days).
    #[serde(rename = "disk_cache_ttl_secs")]
    pub disk_cache_ttl_secs: u64,
    /// WQ-8: named endpoint with the `embed` capability. Empty = legacy
    /// `provider` path. Effective model = `model` when set, else the
    /// endpoint's `models.embed`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub endpoint: String,
    /// WQ-8: authoritative embedding dimension (default 768, always
    /// serialized). A JSON `0` is normalized to 768 during config load.
    pub dimensions: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ReasoningConfig {
    /// hybrid, ollama, gemini, openai_compat, claude, cursor, ide_sampling, none
    /// (`ide_sampling`/`mcp_sampling` = reasoning via MCP
    /// `sampling/createMessage` with the lm-bridge → ollama fallback chain;
    /// the default in plugin runtime mode).
    pub provider: String,
    /// auto or an explicit Ollama/cloud model
    pub model: String,
    /// legacy; migrated into clouds.gemini
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<GeminiKeyConfig>,
    #[serde(skip_serializing_if = "clouds_is_empty")]
    pub clouds: CloudsConfig,
    #[serde(skip_serializing_if = "routing_is_empty")]
    pub routing: RoutingConfig,
    /// S/M/L/XL
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub model_overrides: HashMap<String, String>,
    #[serde(rename = "context_only_fallback")]
    pub context_only_fallback: bool,
    #[serde(rename = "always_smallest_local")]
    pub always_smallest_local: bool,
    /// Enables the Cursor/VS Code LM bridge (provider "cursor") when the host RPC is up.
    #[serde(rename = "use_ide_provided_models")]
    pub use_ide_provided_models: bool,
}

fn clouds_is_empty(c: &CloudsConfig) -> bool {
    c.gemini.keys.is_empty()
        && c.openai_compat.base_url.is_empty()
        && c.openai_compat.api_key.is_empty()
        && c.openai_compat.model.is_empty()
        && c.claude.api_key.is_empty()
        && c.claude.model.is_empty()
}

fn routing_is_empty(r: &RoutingConfig) -> bool {
    r.mode.is_empty()
        && r.local_provider.is_empty()
        && r.cloud_provider.is_empty()
        && r.cloud_fallback_order.is_empty()
        && !r.use_cloud_when_no_gpu
        && r.local_timeout_ms == 0
}

/// Holds multi-cloud credentials (plug-and-play via wizard/GUI).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CloudsConfig {
    #[serde(skip_serializing_if = "gemini_keys_is_empty")]
    pub gemini: GeminiCloudConfig,
    #[serde(skip_serializing_if = "openai_compat_is_empty")]
    pub openai_compat: OpenAICompatCloudConfig,
    #[serde(skip_serializing_if = "claude_is_empty")]
    pub claude: ClaudeCloudConfig,
}

fn gemini_keys_is_empty(g: &GeminiCloudConfig) -> bool {
    g.keys.is_empty()
}

fn openai_compat_is_empty(o: &OpenAICompatCloudConfig) -> bool {
    o.base_url.is_empty() && o.api_key.is_empty() && o.model.is_empty()
}

fn claude_is_empty(c: &ClaudeCloudConfig) -> bool {
    c.api_key.is_empty() && c.model.is_empty()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeminiCloudConfig {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<GeminiKeyConfig>,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OpenAICompatCloudConfig {
    #[serde(rename = "base_url")]
    pub base_url: String,
    #[serde(rename = "api_key")]
    pub api_key: String,
    pub model: String,
}

impl std::fmt::Debug for OpenAICompatCloudConfig {
    /// WQ-8 (contracts §2.2/D4): the API key never appears in `Debug` output.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAICompatCloudConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &redacted_debug_value(&self.api_key))
            .field("model", &self.model)
            .finish()
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClaudeCloudConfig {
    #[serde(rename = "api_key")]
    pub api_key: String,
    pub model: String,
}

impl std::fmt::Debug for ClaudeCloudConfig {
    /// WQ-8 (contracts §2.2/D4): the API key never appears in `Debug` output.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeCloudConfig")
            .field("api_key", &redacted_debug_value(&self.api_key))
            .field("model", &self.model)
            .finish()
    }
}

/// `Debug` rendering for a plain `String` secret: empty stays empty (the
/// settings API distinguishes "unset" from "set"), anything else is `"***"`.
fn redacted_debug_value(value: &str) -> &'static str {
    if value.is_empty() {
        ""
    } else {
        "***"
    }
}

/// Controls hybrid local/cloud routing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RoutingConfig {
    /// auto
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub local_provider: String,
    /// auto|gemini|openai_compat|claude
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cloud_provider: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cloud_fallback_order: Vec<String>,
    #[serde(rename = "use_cloud_when_no_gpu")]
    pub use_cloud_when_no_gpu: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub local_timeout_ms: i64,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

// ---------------------------------------------------------------------------
// WQ-8 endpoint registry: kind/auth/cost/origin tables and pure validation.
//
// Everything in this section is I/O-free: the environment is passed as a
// lookup closure, so the settings engine, the wizard and the tests can reuse
// the same rules (contracts §2.2, §2.6, §5.1).
// ---------------------------------------------------------------------------

/// WQ-8 (contracts §2.6): transport kind of an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EndpointKind {
    OpenAiChat,
    OpenAiEmbed,
    AnthropicMessages,
    Gemini,
    Ollama,
    ClaudeCode,
    Codex,
    Opencode,
    Muse,
    Antigravity,
    Pi,
}

impl EndpointKind {
    /// Every kind, in contracts-table order.
    pub const ALL: [EndpointKind; 11] = [
        EndpointKind::OpenAiChat,
        EndpointKind::OpenAiEmbed,
        EndpointKind::AnthropicMessages,
        EndpointKind::Gemini,
        EndpointKind::Ollama,
        EndpointKind::ClaudeCode,
        EndpointKind::Codex,
        EndpointKind::Opencode,
        EndpointKind::Muse,
        EndpointKind::Antigravity,
        EndpointKind::Pi,
    ];

    /// Parses the frozen snake_case kind string.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.trim() {
            "openai_chat" => EndpointKind::OpenAiChat,
            "openai_embed" => EndpointKind::OpenAiEmbed,
            "anthropic_messages" => EndpointKind::AnthropicMessages,
            "gemini" => EndpointKind::Gemini,
            "ollama" => EndpointKind::Ollama,
            "claude_code" => EndpointKind::ClaudeCode,
            "codex" => EndpointKind::Codex,
            "opencode" => EndpointKind::Opencode,
            "muse" => EndpointKind::Muse,
            "antigravity" => EndpointKind::Antigravity,
            "pi" => EndpointKind::Pi,
            _ => return None,
        })
    }

    /// Frozen snake_case kind string.
    pub fn as_str(&self) -> &'static str {
        match self {
            EndpointKind::OpenAiChat => "openai_chat",
            EndpointKind::OpenAiEmbed => "openai_embed",
            EndpointKind::AnthropicMessages => "anthropic_messages",
            EndpointKind::Gemini => "gemini",
            EndpointKind::Ollama => "ollama",
            EndpointKind::ClaudeCode => "claude_code",
            EndpointKind::Codex => "codex",
            EndpointKind::Opencode => "opencode",
            EndpointKind::Muse => "muse",
            EndpointKind::Antigravity => "antigravity",
            EndpointKind::Pi => "pi",
        }
    }

    /// HTTP transports (including native Ollama).
    pub fn is_http(&self) -> bool {
        matches!(
            self,
            EndpointKind::OpenAiChat
                | EndpointKind::OpenAiEmbed
                | EndpointKind::AnthropicMessages
                | EndpointKind::Gemini
                | EndpointKind::Ollama
        )
    }

    /// Agent transports (through `ibis-agents`).
    pub fn is_agent(&self) -> bool {
        !self.is_http()
    }

    /// The kind can generate chat completions.
    pub fn supports_chat(&self) -> bool {
        !matches!(self, EndpointKind::OpenAiEmbed)
    }

    /// The kind can produce embeddings.
    pub fn supports_embed(&self) -> bool {
        matches!(
            self,
            EndpointKind::OpenAiEmbed | EndpointKind::Gemini | EndpointKind::Ollama
        )
    }

    /// Default auth mode when `EndpointConfig::auth` is empty (§2.2/§2.6).
    pub fn default_auth(&self) -> EndpointAuth {
        match self {
            EndpointKind::OpenAiChat | EndpointKind::OpenAiEmbed => EndpointAuth::Bearer,
            EndpointKind::AnthropicMessages => EndpointAuth::Header,
            EndpointKind::Gemini => EndpointAuth::Query,
            EndpointKind::Ollama => EndpointAuth::None,
            EndpointKind::ClaudeCode
            | EndpointKind::Codex
            | EndpointKind::Opencode
            | EndpointKind::Muse
            | EndpointKind::Antigravity
            | EndpointKind::Pi => EndpointAuth::None,
        }
    }

    /// Default `auth_name` for header/query auth.
    pub fn default_auth_name(&self) -> Option<&'static str> {
        self.default_auth().default_name()
    }

    /// Built-in agent backend key for agent kinds (empty for HTTP kinds).
    pub fn agent_backend_key(&self) -> Option<&'static str> {
        match self {
            EndpointKind::ClaudeCode => Some("claude"),
            EndpointKind::Codex => Some("codex"),
            EndpointKind::Opencode => Some("opencode"),
            EndpointKind::Muse => Some("muse"),
            EndpointKind::Antigravity => Some("antigravity"),
            EndpointKind::Pi => Some("pi"),
            _ => None,
        }
    }
}

impl std::fmt::Display for EndpointKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// WQ-8 (contracts §2.2): credential transport for HTTP endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EndpointAuth {
    None,
    Bearer,
    Header,
    Query,
}

impl EndpointAuth {
    /// Parses the frozen auth string. Empty is not a mode: callers select the
    /// kind default first.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.trim() {
            "none" => EndpointAuth::None,
            "bearer" => EndpointAuth::Bearer,
            "header" => EndpointAuth::Header,
            "query" => EndpointAuth::Query,
            _ => return None,
        })
    }

    /// Frozen snake_case auth string.
    pub fn as_str(&self) -> &'static str {
        match self {
            EndpointAuth::None => "none",
            EndpointAuth::Bearer => "bearer",
            EndpointAuth::Header => "header",
            EndpointAuth::Query => "query",
        }
    }

    /// Default header/query name (§2.2).
    pub fn default_name(&self) -> Option<&'static str> {
        match self {
            EndpointAuth::Header => Some("x-api-key"),
            EndpointAuth::Query => Some("key"),
            EndpointAuth::None | EndpointAuth::Bearer => None,
        }
    }
}

impl std::fmt::Display for EndpointAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// WQ-8 (contracts §2.2/§D5): billing class of an endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum EndpointCost {
    Free,
    Subscription,
    #[default]
    Paid,
}

impl EndpointCost {
    /// Parses `free` | `subscription` | `paid`.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.trim() {
            "free" => EndpointCost::Free,
            "subscription" => EndpointCost::Subscription,
            "paid" => EndpointCost::Paid,
            _ => return None,
        })
    }

    /// Frozen snake_case cost string.
    pub fn as_str(&self) -> &'static str {
        match self {
            EndpointCost::Free => "free",
            EndpointCost::Subscription => "subscription",
            EndpointCost::Paid => "paid",
        }
    }
}

impl std::fmt::Display for EndpointCost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// WQ-8 (contracts §2.2): where an endpoint runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum EndpointOrigin {
    Local,
    #[default]
    Cloud,
}

impl EndpointOrigin {
    /// Parses `local` | `cloud`.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.trim() {
            "local" => EndpointOrigin::Local,
            "cloud" => EndpointOrigin::Cloud,
            _ => return None,
        })
    }

    /// Frozen snake_case origin string.
    pub fn as_str(&self) -> &'static str {
        match self {
            EndpointOrigin::Local => "local",
            EndpointOrigin::Cloud => "cloud",
        }
    }

    /// Default origin: `local` when `base_url` points at loopback, else
    /// `cloud` (§2.2).
    pub fn for_base_url(base_url: &str) -> Self {
        match http_url_host(base_url) {
            Some(host) if is_loopback_host(host) => EndpointOrigin::Local,
            _ => EndpointOrigin::Cloud,
        }
    }
}

impl std::fmt::Display for EndpointOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// WQ-8 (contracts §2.5): tool permission policy for agent roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentPermission {
    DenyAll,
    ReadOnly,
    Ask,
    Allow,
}

impl AgentPermission {
    /// Parses `deny_all` | `read_only` | `ask` | `allow`.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.trim() {
            "deny_all" => AgentPermission::DenyAll,
            "read_only" => AgentPermission::ReadOnly,
            "ask" => AgentPermission::Ask,
            "allow" => AgentPermission::Allow,
            _ => return None,
        })
    }

    /// Frozen snake_case permission string.
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentPermission::DenyAll => "deny_all",
            AgentPermission::ReadOnly => "read_only",
            AgentPermission::Ask => "ask",
            AgentPermission::Allow => "allow",
        }
    }
}

impl std::fmt::Display for AgentPermission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Built-in `ai.agent_backends` keys (contracts §2.5). The registry
/// materializes all six; the on-disk map may be empty or partial.
pub const AGENT_BACKEND_KEYS: [&str; 6] =
    ["claude", "codex", "opencode", "muse", "antigravity", "pi"];

/// True when `key` is one of the six built-in agent backend keys.
pub fn is_builtin_agent_backend(key: &str) -> bool {
    AGENT_BACKEND_KEYS.contains(&key.trim())
}

/// Endpoint kind a legacy cloud name is reserved for (contracts §5.1):
/// `gemini` -> gemini, `openai_compat` -> openai_chat, `claude` ->
/// anthropic_messages.
pub fn legacy_endpoint_kind(name: &str) -> Option<EndpointKind> {
    match name.trim() {
        "gemini" => Some(EndpointKind::Gemini),
        "openai_compat" => Some(EndpointKind::OpenAiChat),
        "claude" => Some(EndpointKind::AnthropicMessages),
        _ => None,
    }
}

/// Legacy cloud name for an endpoint kind (inverse of
/// [`legacy_endpoint_kind`]).
pub fn legacy_endpoint_name(kind: EndpointKind) -> Option<&'static str> {
    match kind {
        EndpointKind::Gemini => Some("gemini"),
        EndpointKind::OpenAiChat => Some("openai_compat"),
        EndpointKind::AnthropicMessages => Some("claude"),
        _ => None,
    }
}

/// Pure environment lookup (`None` = variable unset or empty).
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Frozen validation codes (contracts §5.1), plus two extensions:
/// `invalid_name` (malformed endpoint name) and `invalid_dimension` (zero
/// dimension). Both are reported as contract gaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValidationCode {
    InvalidKind,
    InvalidAuth,
    InvalidUrl,
    MissingModel,
    MissingCredential,
    UnknownEndpoint,
    DuplicateName,
    InvalidFallbackOrder,
    DimensionMismatch,
    UnknownAgentBackend,
    AgentDisabled,
    InvalidPermission,
    ReservedName,
    InvalidName,
    InvalidDimension,
}

impl ValidationCode {
    /// Frozen snake_case error code.
    pub fn as_str(&self) -> &'static str {
        match self {
            ValidationCode::InvalidKind => "invalid_kind",
            ValidationCode::InvalidAuth => "invalid_auth",
            ValidationCode::InvalidUrl => "invalid_url",
            ValidationCode::MissingModel => "missing_model",
            ValidationCode::MissingCredential => "missing_credential",
            ValidationCode::UnknownEndpoint => "unknown_endpoint",
            ValidationCode::DuplicateName => "duplicate_name",
            ValidationCode::InvalidFallbackOrder => "invalid_fallback_order",
            ValidationCode::DimensionMismatch => "dimension_mismatch",
            ValidationCode::UnknownAgentBackend => "unknown_agent_backend",
            ValidationCode::AgentDisabled => "agent_disabled",
            ValidationCode::InvalidPermission => "invalid_permission",
            ValidationCode::ReservedName => "reserved_name",
            ValidationCode::InvalidName => "invalid_name",
            ValidationCode::InvalidDimension => "invalid_dimension",
        }
    }
}

impl std::fmt::Display for ValidationCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One typed validation failure with an actionable message. The settings
/// engine maps this onto its `ValidationError` DTO in a later phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigValidationError {
    pub code: ValidationCode,
    pub field: String,
    pub message: String,
    pub action: String,
}

impl ConfigValidationError {
    pub fn new(
        code: ValidationCode,
        field: impl Into<String>,
        message: impl Into<String>,
        action: impl Into<String>,
    ) -> Self {
        ConfigValidationError {
            code,
            field: field.into(),
            message: message.into(),
            action: action.into(),
        }
    }

    /// Prefixes `field` with a config path (e.g. `ai.endpoints.<name>`).
    pub fn prefixed(mut self, prefix: &str) -> Self {
        self.field = if self.field.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}.{}", self.field)
        };
        self
    }
}

impl std::fmt::Display for ConfigValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}): {}; action: {}",
            self.code.as_str(),
            self.field,
            self.message,
            self.action
        )
    }
}

impl std::error::Error for ConfigValidationError {}

/// True when `url` is an absolute `http(s)://host...` URL.
pub fn is_valid_http_url(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() || url.chars().any(char::is_whitespace) {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return false;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.find(']').map(|end| end > 0).unwrap_or(false)
    } else {
        let host = host_port.split(':').next().unwrap_or("");
        !host.is_empty()
    }
}

/// Host part of an absolute `http(s)` URL (brackets stripped for IPv6).
pub fn http_url_host(url: &str) -> Option<&str> {
    let url = url.trim();
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(stripped) = host_port.strip_prefix('[') {
        let end = stripped.find(']')?;
        return Some(&stripped[..end]);
    }
    let host = host_port.split(':').next().unwrap_or("");
    (!host.is_empty()).then_some(host)
}

/// True for `localhost` and IPv4/IPv6 loopback literals.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Read-only context for endpoint validation (no I/O).
#[derive(Debug, Clone, Copy)]
pub struct EndpointValidationContext<'a> {
    /// Explicit agent backends; built-in keys are always accepted.
    pub agent_backends: &'a BTreeMap<String, AgentBackendConfig>,
    /// Legacy reasoning config: reserved names and migrated credentials.
    pub legacy: &'a ReasoningConfig,
}

impl<'a> EndpointValidationContext<'a> {
    /// Builds the context from an AI config.
    pub fn from_ai(ai: &'a AIConfig) -> Self {
        EndpointValidationContext {
            agent_backends: &ai.agent_backends,
            legacy: &ai.reasoning,
        }
    }
}

impl EndpointConfig {
    /// Parsed kind (`None` = unknown/empty).
    pub fn kind(&self) -> Option<EndpointKind> {
        EndpointKind::parse(&self.kind)
    }

    /// Effective auth: explicit value, else the kind default (bearer for an
    /// unknown kind). Validation reports typos; this never fails.
    pub fn effective_auth(&self) -> EndpointAuth {
        EndpointAuth::parse(&self.auth)
            .or_else(|| self.kind().map(|kind| kind.default_auth()))
            .unwrap_or(EndpointAuth::Bearer)
    }

    /// Effective header/query name: explicit `auth_name`, else the auth-mode
    /// default (`x-api-key` / `key`).
    pub fn effective_auth_name(&self) -> Option<&str> {
        let explicit = self.auth_name.trim();
        if !explicit.is_empty() {
            return Some(explicit);
        }
        self.effective_auth().default_name()
    }

    /// Effective billing class (unknown values resolve to `paid`).
    pub fn effective_cost(&self) -> EndpointCost {
        EndpointCost::parse(&self.cost).unwrap_or_default()
    }

    /// Effective origin (unknown values resolve from `base_url`).
    pub fn effective_origin(&self) -> EndpointOrigin {
        EndpointOrigin::parse(&self.origin)
            .unwrap_or_else(|| EndpointOrigin::for_base_url(&self.base_url))
    }

    /// Effective embedding dimension (`None` -> 768).
    pub fn effective_dimensions(&self) -> usize {
        self.dimensions.unwrap_or(DEFAULT_EMBEDDING_DIMENSIONS)
    }

    /// Agent backend key: `backend` when set, else the kind's default backend
    /// key (contracts §2.2). `kind: "claude_code"` therefore resolves to
    /// `claude`; the other agent kinds default to their own key. Unknown kinds
    /// fall back to the raw kind string (validation reports the typo).
    pub fn effective_backend(&self) -> &str {
        let backend = self.backend.trim();
        if !backend.is_empty() {
            return backend;
        }
        self.kind()
            .and_then(|kind| kind.agent_backend_key())
            .unwrap_or_else(|| self.kind.trim())
    }

    /// Resolves the HTTP credential: inline `api_key` (file) wins over
    /// `api_key_env` (environment). `None` = unset/empty.
    pub fn resolve_api_key(&self, env: EnvLookup<'_>) -> Option<String> {
        let inline = self.api_key.get().trim();
        if !inline.is_empty() {
            return Some(inline.to_string());
        }
        let name = self.api_key_env.trim();
        if name.is_empty() {
            return None;
        }
        env(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    /// True when the endpoint has a usable credential for its auth mode.
    /// Gemini endpoints may carry the multi-key pool instead of `api_key`.
    pub fn has_credential(&self, env: EnvLookup<'_>) -> bool {
        if self.effective_auth() == EndpointAuth::None {
            return true;
        }
        if self.kind() == Some(EndpointKind::Gemini)
            && self.keys.iter().any(|key| !key.key.trim().is_empty())
        {
            return true;
        }
        self.resolve_api_key(env).is_some()
    }

    /// The kind can generate chat completions.
    pub fn supports_chat(&self) -> bool {
        self.kind()
            .map(|kind| kind.supports_chat())
            .unwrap_or(false)
    }

    /// The kind can produce embeddings.
    pub fn supports_embed(&self) -> bool {
        self.kind()
            .map(|kind| kind.supports_embed())
            .unwrap_or(false)
    }
}

/// Validates endpoint-name syntax: `[A-Za-z0-9._-]{1,64}`, no surrounding
/// whitespace.
pub fn validate_endpoint_name(name: &str) -> Result<(), ConfigValidationError> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name == name.trim()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if valid {
        return Ok(());
    }
    Err(ConfigValidationError::new(
        ValidationCode::InvalidName,
        "name",
        format!("endpoint name '{name}' must match [A-Za-z0-9._-]{{1,64}}"),
        "Use 1-64 ASCII letters, digits, dots, underscores or dashes.",
    ))
}

/// Reserved-name rule (contracts §5.1): the legacy names `gemini`,
/// `openai_compat` and `claude` are reserved for their migrated kind while
/// the corresponding legacy credentials exist.
pub fn validate_reserved_endpoint_name(
    name: &str,
    kind: EndpointKind,
    legacy: &ReasoningConfig,
) -> Result<(), ConfigValidationError> {
    let Some(expected) = legacy_endpoint_kind(name) else {
        return Ok(());
    };
    if !legacy.cloud_has_credentials(name) || kind == expected {
        return Ok(());
    }
    Err(ConfigValidationError::new(
        ValidationCode::ReservedName,
        "name",
        format!(
            "endpoint name '{name}' is reserved for the migrated legacy '{}' endpoint",
            expected.as_str()
        ),
        format!(
            "Use kind '{}' or choose another endpoint name.",
            expected.as_str()
        ),
    ))
}

/// Validates one endpoint entry (contracts §2.2): name, kind, auth, URL,
/// required models, credential presence, dimension and agent backend key.
/// Pure: the environment is a lookup closure.
pub fn validate_endpoint(
    name: &str,
    endpoint: &EndpointConfig,
    ctx: &EndpointValidationContext<'_>,
    env: EnvLookup<'_>,
) -> Result<(), ConfigValidationError> {
    validate_endpoint_name(name)?;
    let kind = EndpointKind::parse(&endpoint.kind).ok_or_else(|| {
        let kinds = EndpointKind::ALL
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        ConfigValidationError::new(
            ValidationCode::InvalidKind,
            "kind",
            format!("unknown endpoint kind '{}'", endpoint.kind),
            format!("Use one of: {kinds}."),
        )
    })?;
    validate_reserved_endpoint_name(name, kind, ctx.legacy)?;

    let auth = if endpoint.auth.trim().is_empty() {
        kind.default_auth()
    } else {
        EndpointAuth::parse(&endpoint.auth).ok_or_else(|| {
            ConfigValidationError::new(
                ValidationCode::InvalidAuth,
                "auth",
                format!("unknown auth mode '{}'", endpoint.auth),
                "Use none, bearer, header or query; empty selects the kind default.",
            )
        })?
    };
    if kind.is_agent() && auth != EndpointAuth::None {
        return Err(ConfigValidationError::new(
            ValidationCode::InvalidAuth,
            "auth",
            "agent endpoints authenticate through the vendor store",
            "Leave auth empty or set it to none for agent kinds.",
        ));
    }

    if kind.is_http() && !is_valid_http_url(&endpoint.base_url) {
        return Err(ConfigValidationError::new(
            ValidationCode::InvalidUrl,
            "base_url",
            format!("'{}' is not an absolute http(s) URL", endpoint.base_url),
            "Set base_url to an absolute http(s) URL, including the API prefix.",
        ));
    }

    if kind.supports_chat() && endpoint.models.chat.trim().is_empty() {
        return Err(ConfigValidationError::new(
            ValidationCode::MissingModel,
            "models.chat",
            format!("endpoint '{name}' has no chat model"),
            "Set models.chat for this kind.",
        ));
    }
    if kind == EndpointKind::OpenAiEmbed && endpoint.models.embed.trim().is_empty() {
        return Err(ConfigValidationError::new(
            ValidationCode::MissingModel,
            "models.embed",
            format!("endpoint '{name}' has no embedding model"),
            "Set models.embed for openai_embed.",
        ));
    }

    if let Some(dimensions) = endpoint.dimensions {
        if dimensions == 0 {
            return Err(ConfigValidationError::new(
                ValidationCode::InvalidDimension,
                "dimensions",
                format!("endpoint '{name}' declares a zero dimension"),
                "Set dimensions to a positive integer or remove it (default 768).",
            ));
        }
    }

    if auth != EndpointAuth::None && !endpoint.has_credential(env) {
        // contracts §2.7: a `gemini` endpoint may rely on the legacy
        // `clouds.gemini.keys` when it carries no keys of its own.
        let legacy_gemini =
            kind == EndpointKind::Gemini && ctx.legacy.cloud_has_credentials("gemini");
        if !legacy_gemini {
            return Err(ConfigValidationError::new(
                ValidationCode::MissingCredential,
                "api_key",
                format!(
                    "endpoint '{name}' uses auth '{}' but has no credential",
                    auth.as_str()
                ),
                "Set api_key (file) or api_key_env (environment); the file value wins.",
            ));
        }
    }

    if kind.is_agent() {
        let backend = endpoint.effective_backend();
        if !is_builtin_agent_backend(backend) && !ctx.agent_backends.contains_key(backend) {
            return Err(ConfigValidationError::new(
                ValidationCode::UnknownAgentBackend,
                "backend",
                format!("agent endpoint '{name}' references unknown backend '{backend}'"),
                "Use a built-in key (claude, codex, opencode, muse, antigravity, pi) or add it to ai.agent_backends.",
            ));
        }
    }

    Ok(())
}

/// Validates one `ai.agent_backends` entry: built-in key and permission
/// strings. Empty permission strings mean "default" and are accepted.
pub fn validate_agent_backend(
    key: &str,
    backend: &AgentBackendConfig,
) -> Result<(), ConfigValidationError> {
    if !is_builtin_agent_backend(key) {
        return Err(ConfigValidationError::new(
            ValidationCode::UnknownAgentBackend,
            key,
            format!("unknown agent backend '{key}'"),
            "Use one of: claude, codex, opencode, muse, antigravity, pi.",
        ));
    }
    for (field, value) in [
        (
            "permissions.reasoning",
            backend.permissions.reasoning.as_str(),
        ),
        (
            "permissions.delegation",
            backend.permissions.delegation.as_str(),
        ),
    ] {
        if !value.trim().is_empty() && AgentPermission::parse(value).is_none() {
            return Err(ConfigValidationError::new(
                ValidationCode::InvalidPermission,
                field,
                format!("unknown permission '{value}'"),
                "Use deny_all, read_only, ask or allow.",
            ));
        }
    }
    Ok(())
}

/// True when `key` names a usable agent backend: a built-in key or an
/// explicit map entry, and the backend is enabled (explicit opt-in).
pub fn validate_agent_backend_reference(
    key: &str,
    agent_backends: &BTreeMap<String, AgentBackendConfig>,
) -> Result<(), ConfigValidationError> {
    if !is_builtin_agent_backend(key) && !agent_backends.contains_key(key) {
        return Err(ConfigValidationError::new(
            ValidationCode::UnknownAgentBackend,
            "backend",
            format!("unknown agent backend '{key}'"),
            "Use a built-in key or add it to ai.agent_backends.",
        ));
    }
    let enabled = agent_backends
        .get(key)
        .map(|backend| backend.enabled)
        .unwrap_or(false);
    if !enabled {
        return Err(ConfigValidationError::new(
            ValidationCode::AgentDisabled,
            "backend",
            format!("agent backend '{key}' is disabled"),
            "Enable it in ai.agent_backends before selecting the endpoint.",
        ));
    }
    Ok(())
}

/// Validates the effective embedding selection (contracts §2.3): positive
/// dimension, existing embed-capable endpoint, a model and a matching
/// dimension.
pub fn validate_embedding_selection(ai: &AIConfig) -> Result<(), ConfigValidationError> {
    if ai.embedding.dimensions == 0 {
        return Err(ConfigValidationError::new(
            ValidationCode::InvalidDimension,
            "ai.embedding.dimensions",
            "embedding dimension must be greater than zero",
            "Use a positive dimension (default 768).",
        ));
    }
    let name = ai.embedding.endpoint.trim();
    if name.is_empty() {
        return Ok(());
    }
    let Some(endpoint) = ai.endpoints.get(name) else {
        return Err(ConfigValidationError::new(
            ValidationCode::UnknownEndpoint,
            "ai.embedding.endpoint",
            format!("embedding endpoint '{name}' is not defined in ai.endpoints"),
            "Add the endpoint or clear ai.embedding.endpoint.",
        ));
    };
    let Some(kind) = endpoint.kind() else {
        return Err(ConfigValidationError::new(
            ValidationCode::InvalidKind,
            format!("ai.endpoints.{name}.kind"),
            format!("embedding endpoint '{name}' has an unknown kind"),
            "Set a valid kind on the endpoint.",
        ));
    };
    if !kind.supports_embed() {
        return Err(ConfigValidationError::new(
            ValidationCode::InvalidKind,
            format!("ai.endpoints.{name}.kind"),
            format!(
                "endpoint '{name}' kind '{}' has no embed capability",
                kind.as_str()
            ),
            "Use openai_embed, gemini or ollama.",
        ));
    }
    if ai.embedding.model.trim().is_empty() && endpoint.models.embed.trim().is_empty() {
        return Err(ConfigValidationError::new(
            ValidationCode::MissingModel,
            "ai.embedding.model",
            format!("embedding endpoint '{name}' has no model"),
            "Set ai.embedding.model or the endpoint's models.embed.",
        ));
    }
    if let Some(dimensions) = endpoint.dimensions {
        if dimensions != ai.embedding.dimensions {
            return Err(ConfigValidationError::new(
                ValidationCode::DimensionMismatch,
                "ai.embedding.dimensions",
                format!(
                    "configured dimension {} does not match endpoint '{name}' dimensions {dimensions}",
                    ai.embedding.dimensions
                ),
                "Align ai.embedding.dimensions with the endpoint or remove the endpoint dimension.",
            ));
        }
    }
    Ok(())
}

/// Validates the fallback order shape: non-empty, trimmed and unique entries.
/// Unknown entries are not an error (assembly skips them with a warning,
/// contracts §2.7); use [`unknown_fallback_entries`] for diagnostics.
pub fn validate_fallback_order(order: &[String]) -> Result<(), ConfigValidationError> {
    let mut seen = std::collections::BTreeSet::new();
    for entry in order {
        let name = entry.trim();
        if name.is_empty() || name != entry || !seen.insert(name) {
            return Err(ConfigValidationError::new(
                ValidationCode::InvalidFallbackOrder,
                "ai.reasoning.routing.cloud_fallback_order",
                format!("invalid fallback entry '{entry}' (empty, untrimmed or duplicated)"),
                "List each endpoint name once, without surrounding whitespace.",
            ));
        }
    }
    Ok(())
}

/// Fallback-order entries that do not name a configured endpoint.
pub fn unknown_fallback_entries(
    order: &[String],
    endpoints: &BTreeMap<String, EndpointConfig>,
) -> Vec<String> {
    order
        .iter()
        .filter(|name| !endpoints.contains_key(name.trim()))
        .cloned()
        .collect()
}

/// Built-in `ai.reasoning.provider` values (contracts §2.4).
pub const REASONING_BUILTIN_PROVIDERS: [&str; 9] = [
    "hybrid",
    "ollama",
    "gemini",
    "openai_compat",
    "claude",
    "cursor",
    "ide_sampling",
    "mcp_sampling",
    "none",
];

/// Validates `ai.reasoning.provider`: a built-in value or an endpoint name.
pub fn validate_reasoning_provider(ai: &AIConfig) -> Result<(), ConfigValidationError> {
    let provider = ai.reasoning.provider.trim();
    if provider.is_empty() {
        return Ok(());
    }
    let lowered = provider.to_ascii_lowercase();
    if REASONING_BUILTIN_PROVIDERS.contains(&lowered.as_str())
        || ai.endpoints.contains_key(provider)
    {
        return Ok(());
    }
    Err(ConfigValidationError::new(
        ValidationCode::UnknownEndpoint,
        "ai.reasoning.provider",
        format!("reasoning provider '{provider}' is neither a built-in nor an endpoint"),
        "Use a built-in provider or add the endpoint to ai.endpoints.",
    ))
}

/// Full pure validation sweep over the WQ-8 AI configuration. Returns every
/// error found (empty = valid); used by the settings engine and the wizard.
pub fn validate_ai_config(ai: &AIConfig, env: EnvLookup<'_>) -> Vec<ConfigValidationError> {
    let ctx = EndpointValidationContext::from_ai(ai);
    let mut errors = Vec::new();
    for (name, endpoint) in &ai.endpoints {
        if let Err(error) = validate_endpoint(name, endpoint, &ctx, env) {
            errors.push(error.prefixed(&format!("ai.endpoints.{name}")));
        }
    }
    for (key, backend) in &ai.agent_backends {
        if let Err(error) = validate_agent_backend(key, backend) {
            errors.push(error.prefixed("ai.agent_backends"));
        }
    }
    if let Err(error) = validate_reasoning_provider(ai) {
        errors.push(error);
    }
    if let Err(error) = validate_fallback_order(&ai.reasoning.routing.cloud_fallback_order) {
        errors.push(error);
    }
    if let Err(error) = validate_embedding_selection(ai) {
        errors.push(error);
    }
    errors
}

// ---------------------------------------------------------------------------
// WQ-10 T0.2 — runtime topology config (`db.*`, `runtime.*`).
//
// T0.1 falsified H1: two real clients on a shared SurrealDB 4.0 hit
// `memory_add` transaction conflicts (3.4% / 36.5% write errors) because the
// retry predicate misses the "failed transaction" wording. T1.1 (remote
// gating) is therefore resized/dropped. This block is config-only and
// default-off: `db.mode=embedded`, `db.required=true`, `runtime.role=all` and
// the full duty list reproduce today's behavior exactly, and no runtime path
// reads these values yet.
// ---------------------------------------------------------------------------

/// `db.mode` (WQ-10 §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbMode {
    /// Current behavior: `ensure_database` owns an embedded sidecar.
    Embedded,
    /// An externally managed SurrealDB (inert until T1.1).
    Remote,
}

impl DbMode {
    /// Every mode, in spec order.
    pub const ALL: [DbMode; 2] = [DbMode::Embedded, DbMode::Remote];

    /// Frozen snake_case value.
    pub fn as_str(self) -> &'static str {
        match self {
            DbMode::Embedded => DB_MODE_EMBEDDED,
            DbMode::Remote => DB_MODE_REMOTE,
        }
    }

    /// Parses a mode (trimmed, case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            DB_MODE_EMBEDDED => Some(DbMode::Embedded),
            DB_MODE_REMOTE => Some(DbMode::Remote),
            _ => None,
        }
    }
}

/// `runtime.role` (WQ-10 §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeRole {
    /// MCP/query surface only.
    Mcp,
    /// Log ingestion only (WQ-11 hand-off).
    Ingest,
    /// Background duties only.
    Worker,
    /// Current behavior: every surface and every duty.
    All,
    /// Opt-in capabilities/affinity negotiation.
    Auto,
}

impl RuntimeRole {
    /// Every role, in spec order.
    pub const ALL: [RuntimeRole; 5] = [
        RuntimeRole::Mcp,
        RuntimeRole::Ingest,
        RuntimeRole::Worker,
        RuntimeRole::All,
        RuntimeRole::Auto,
    ];

    /// Frozen snake_case value.
    pub fn as_str(self) -> &'static str {
        match self {
            RuntimeRole::Mcp => RUNTIME_ROLE_MCP,
            RuntimeRole::Ingest => RUNTIME_ROLE_INGEST,
            RuntimeRole::Worker => RUNTIME_ROLE_WORKER,
            RuntimeRole::All => RUNTIME_ROLE_ALL,
            RuntimeRole::Auto => RUNTIME_ROLE_AUTO,
        }
    }

    /// Parses a role (trimmed, case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            RUNTIME_ROLE_MCP => Some(RuntimeRole::Mcp),
            RUNTIME_ROLE_INGEST => Some(RuntimeRole::Ingest),
            RUNTIME_ROLE_WORKER => Some(RuntimeRole::Worker),
            RUNTIME_ROLE_ALL => Some(RuntimeRole::All),
            RUNTIME_ROLE_AUTO => Some(RuntimeRole::Auto),
            _ => None,
        }
    }
}

/// `db.*` (WQ-10 §3.1): additive nested block next to the legacy flat
/// `db_url`/`db_namespace`/`db_database`/`db_user`/`db_password` keys, which
/// stay authoritative for the connection. `required` only matters once T1.1
/// gates the remote path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DbConfig {
    /// `embedded` (default) | `remote`. Unknown values resolve to `embedded`
    /// with a warning; a malformed value never fails the boot.
    pub mode: String,
    /// `remote` + `true` (default): a missing DB fails the boot instead of
    /// degrading. Inert while `mode=embedded`.
    pub required: bool,
}

impl Default for DbConfig {
    fn default() -> Self {
        DbConfig {
            mode: DB_MODE_EMBEDDED.to_string(),
            required: true,
        }
    }
}

impl DbConfig {
    /// Resolves [`DbConfig::mode`] to a known mode. Unknown non-empty values
    /// fall back to `embedded` and produce one warning; an empty value is the
    /// default (no warning). The caller decides where the warning goes.
    pub fn resolve_mode(&self) -> (DbMode, Vec<String>) {
        match DbMode::parse(&self.mode) {
            Some(mode) => (mode, Vec::new()),
            None if self.mode.trim().is_empty() => (DbMode::Embedded, Vec::new()),
            None => (
                DbMode::Embedded,
                vec![format!(
                    "db.mode: unknown value {:?}, using \"embedded\"",
                    self.mode.trim()
                )],
            ),
        }
    }
}

/// `runtime.*` (WQ-10 §3.2). Default `role=all` plus the six built-in duties
/// is exactly today's per-process worker set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RuntimeConfig {
    /// `mcp` | `ingest` | `worker` | `all` (default) | `auto`.
    pub role: String,
    pub leases: RuntimeLeaseConfig,
    pub worker: RuntimeWorkerConfig,
    pub auto: RuntimeAutoConfig,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        RuntimeConfig {
            role: RUNTIME_ROLE_ALL.to_string(),
            leases: RuntimeLeaseConfig::default(),
            worker: RuntimeWorkerConfig::default(),
            auto: RuntimeAutoConfig::default(),
        }
    }
}

/// `runtime.leases.*` (WQ-10 T1.2/T2.1): runtime leases for the schema owner
/// and the background duties. Off by default; `enabled=false` is today's
/// behavior (every process applies the DDL and runs every worker).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RuntimeLeaseConfig {
    /// Master switch. Off by default; WQ-10 T2.2 gates the duties on it too.
    pub enabled: bool,
    /// WQ-10 T1.2: only the `schema` lease owner runs `init_schema` + `migrate`.
    /// Inert while `enabled=false`; `false` restores the pre-T1.2 path.
    pub schema_owner: bool,
    /// Lease TTL in seconds, clamped to [`RUNTIME_LEASE_SECS_MIN`]..=
    /// [`RUNTIME_LEASE_SECS_MAX`] (default 30).
    pub lease_secs: u64,
    /// Heartbeat interval in seconds, clamped to `1..=lease_secs/2`
    /// (default 10).
    pub heartbeat_secs: u64,
}

impl Default for RuntimeLeaseConfig {
    fn default() -> Self {
        RuntimeLeaseConfig {
            enabled: false,
            schema_owner: true,
            lease_secs: RUNTIME_LEASE_SECS_DEFAULT,
            heartbeat_secs: RUNTIME_LEASE_HEARTBEAT_DEFAULT,
        }
    }
}

impl RuntimeLeaseConfig {
    /// Applies the E16 clamps and returns the effective `(lease_secs,
    /// heartbeat_secs)` plus one warning per clamped value. A stock config is
    /// unchanged (30/10).
    pub fn resolve(&self) -> (u64, u64, Vec<String>) {
        let mut warnings = Vec::new();
        let lease_secs = self
            .lease_secs
            .clamp(RUNTIME_LEASE_SECS_MIN, RUNTIME_LEASE_SECS_MAX);
        if lease_secs != self.lease_secs {
            warnings.push(format!(
                "runtime.leases.lease_secs: {} out of range, using {lease_secs}",
                self.lease_secs
            ));
        }
        let max_heartbeat = (lease_secs / 2).max(1);
        let heartbeat_secs = self.heartbeat_secs.clamp(1, max_heartbeat);
        if heartbeat_secs != self.heartbeat_secs {
            warnings.push(format!(
                "runtime.leases.heartbeat_secs: {} out of range, using {heartbeat_secs}",
                self.heartbeat_secs
            ));
        }
        (lease_secs, heartbeat_secs, warnings)
    }
}

impl RuntimeConfig {
    /// Resolves [`RuntimeConfig::role`]; unknown values fall back to `all`
    /// with one warning (an empty value is the default, no warning).
    pub fn resolve_role(&self) -> (RuntimeRole, Vec<String>) {
        match RuntimeRole::parse(&self.role) {
            Some(role) => (role, Vec::new()),
            None if self.role.trim().is_empty() => (RuntimeRole::All, Vec::new()),
            None => (
                RuntimeRole::All,
                vec![format!(
                    "runtime.role: unknown value {:?}, using \"all\"",
                    self.role.trim()
                )],
            ),
        }
    }
}

/// `runtime.worker.*` (WQ-10 §3.2/§3.4): the duties this process may run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RuntimeWorkerConfig {
    /// Duty names: `consolidation`, `notifications`, `polling`, `batch`,
    /// `indexing`, `health`. Default = all six. An explicit empty list means
    /// "no duties"; unknown names are dropped with a warning.
    pub duties: Vec<String>,
}

impl Default for RuntimeWorkerConfig {
    fn default() -> Self {
        RuntimeWorkerConfig {
            duties: default_runtime_duties(),
        }
    }
}

impl RuntimeWorkerConfig {
    /// Filters [`RuntimeWorkerConfig::duties`] to the six known names
    /// (trimmed, lowercased, de-duplicated, order preserved). Unknown names
    /// warn; a non-empty list whose entries are all unknown falls back to the
    /// full default list; an explicit empty list stays empty.
    pub fn resolve_duties(&self) -> (Vec<String>, Vec<String>) {
        resolve_known_names(
            &self.duties,
            &RUNTIME_DUTIES,
            "runtime.worker.duties",
            &default_runtime_duties(),
        )
    }
}

/// `runtime.auto.*` (WQ-10 §3.2): opt-in negotiation for `role=auto`. Off and
/// empty by default; inert until the `auto` role is implemented.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RuntimeAutoConfig {
    /// Capability names: `mcp`, `worker`, `ingest`. Empty = none advertised.
    pub capabilities: Vec<String>,
    /// Allow CPU/GPU-heavy duties on this host. Default `false`.
    #[serde(rename = "allow_heavy")]
    pub allow_heavy: bool,
    pub affinity: RuntimeAffinityConfig,
}

impl RuntimeAutoConfig {
    /// Filters [`RuntimeAutoConfig::capabilities`] to the known names;
    /// unknown names are dropped with a warning.
    pub fn resolve_capabilities(&self) -> (Vec<String>, Vec<String>) {
        resolve_known_names(
            &self.capabilities,
            &RUNTIME_CAPABILITIES,
            "runtime.auto.capabilities",
            &[],
        )
    }
}

/// `runtime.auto.affinity` (WQ-10 §3.2): repo scoping for `role=auto`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RuntimeAffinityConfig {
    /// Repos this host prefers to index/consolidate. Empty = no affinity.
    pub repos: Vec<String>,
}

/// The six default duty names (`runtime.worker.duties`).
pub fn default_runtime_duties() -> Vec<String> {
    RUNTIME_DUTIES
        .iter()
        .map(|name| (*name).to_string())
        .collect()
}

/// Filters `values` to `known` (trimmed, lowercased, de-duplicated, order
/// preserved) and returns the filtered list plus one warning per unknown
/// entry. When every non-empty entry is unknown the `fallback` list is
/// returned instead of an empty one; an empty input stays empty (explicit
/// opt-out) so a missing block and an explicit `[]` stay distinguishable.
fn resolve_known_names(
    values: &[String],
    known: &[&str],
    field: &str,
    fallback: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut resolved: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut saw_entry = false;
    for value in values {
        let name = value.trim().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        saw_entry = true;
        if known.contains(&name.as_str()) {
            if !resolved.contains(&name) {
                resolved.push(name);
            }
        } else {
            warnings.push(format!("{field}: unknown value {name:?}, ignored"));
        }
    }
    if saw_entry && resolved.is_empty() {
        warnings.push(format!(
            "{field}: no known value left, using the default list"
        ));
        return (fallback.to_vec(), warnings);
    }
    (resolved, warnings)
}

/// WQ-13 B6.2/C5 (`identity.continuation.resolve`): who applies a
/// continuation.
///
/// `Task` is the B5 behaviour: machine evidence queues a `memory_reflect` task
/// and only `ibis identity resolve` applies `continued`; a matching
/// `.ibis/identity.json` stays a registered declaration (D1) that resolves the
/// repo id without writing an automatic continuation event. `Declaration`
/// lets a matching `.ibis/identity.json` apply the continuation and record the
/// `identity_continued` event + memory; machine evidence still tasks. `Auto`
/// (C5, opt-in) adds a `JudgeProvider` on the tense machine-evidence brief: a
/// recorded, reversible resolution may apply `continued`/`forked`, and an
/// `ambiguous` verdict keeps the task. The hard invariants are unchanged and
/// non-configurable; the default stays `task`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationResolve {
    Task,
    Declaration,
    Auto,
}

impl ContinuationResolve {
    /// Every policy, in spec order.
    pub const ALL: [ContinuationResolve; 3] = [
        ContinuationResolve::Task,
        ContinuationResolve::Declaration,
        ContinuationResolve::Auto,
    ];

    /// Frozen snake_case value.
    pub fn as_str(self) -> &'static str {
        match self {
            ContinuationResolve::Task => "task",
            ContinuationResolve::Declaration => "declaration",
            ContinuationResolve::Auto => "auto",
        }
    }

    /// Parses a policy (trimmed, case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "task" => Some(ContinuationResolve::Task),
            "declaration" => Some(ContinuationResolve::Declaration),
            "auto" => Some(ContinuationResolve::Auto),
            _ => None,
        }
    }
}

/// `identity.continuation` (WQ-13 B10).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IdentityContinuationConfig {
    /// `task` (default), `declaration` or `auto`; unknown values warn and use
    /// `task`.
    pub resolve: String,
}

impl Default for IdentityContinuationConfig {
    fn default() -> Self {
        IdentityContinuationConfig {
            resolve: "task".into(),
        }
    }
}

impl IdentityContinuationConfig {
    /// Resolves [`IdentityContinuationConfig::resolve`]; unknown values fall
    /// back to `task` (the B5 behaviour) with one warning.
    pub fn resolve_policy(&self) -> (ContinuationResolve, Vec<String>) {
        match ContinuationResolve::parse(&self.resolve) {
            Some(policy) => (policy, Vec::new()),
            None if self.resolve.trim().is_empty() => (ContinuationResolve::Task, Vec::new()),
            None => (
                ContinuationResolve::Task,
                vec![format!(
                    "identity.continuation.resolve: unknown value {:?}, using \"task\"",
                    self.resolve.trim()
                )],
            ),
        }
    }
}

/// WQ-13 B6.2: project-identity knobs (`identity.*`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IdentityConfig {
    pub continuation: IdentityContinuationConfig,
}

/// All application configuration.
///
/// The `Default` impl carries the `Load defaults; serde's container
/// `#[serde(default)]` overlays the file JSON on top of them, mirroring 's
/// `json.Decoder.Decode` into a pre-populated struct.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub port: i64,
    pub bind_address: String,
    /// personal, server, plugin
    #[serde(rename = "runtime_mode")]
    pub runtime_mode: String,
    /// sse, stdio
    pub mode: String,
    #[serde(rename = "db_url")]
    pub db_url: String,
    #[serde(rename = "db_namespace")]
    pub db_namespace: String,
    #[serde(rename = "db_database")]
    pub db_database: String,
    #[serde(rename = "db_user")]
    pub db_user: String,
    #[serde(rename = "db_password")]
    pub db_password: String,
    /// WQ-10 T0.2: additive topology block (`db.mode`, `db.required`). The
    /// flat `db_*` keys above remain authoritative for the connection.
    pub db: DbConfig,
    /// WQ-10 T0.2: additive runtime block (`runtime.role`, `worker.duties`,
    /// `auto.*`). Default = today's behavior; inert until a later task reads
    /// it.
    pub runtime: RuntimeConfig,
    pub ai: AIConfig,
    /// Legacy fallback
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gemini_keys: Vec<GeminiKeyConfig>,
    /// Legacy fallback
    #[serde(rename = "gemini_rpm", skip_serializing_if = "is_zero")]
    pub gemini_default_rpm: i64,
    #[serde(rename = "redmine_url")]
    pub redmine_url: String,
    #[serde(rename = "redmine_key")]
    pub redmine_key: String,
    #[serde(rename = "redmine_concurrency")]
    pub redmine_concurrency: i64,
    #[serde(rename = "code_concurrency")]
    pub code_concurrency: i64,
    #[serde(rename = "db_timeout")]
    pub db_timeout: i64,
    #[serde(rename = "db_data_path")]
    pub db_data_path: String,
    #[serde(rename = "db_auto_update")]
    pub db_auto_update: bool,
    #[serde(rename = "discovery_root")]
    pub discovery_root: String,
    /// seconds
    #[serde(rename = "poll_interval")]
    pub poll_interval: i64,
    #[serde(rename = "auto_scan")]
    pub auto_scan: bool,
    /// Manual list override (absolute paths; match by folder basename)
    #[serde(rename = "git_repos")]
    pub git_repos: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ProjectConfig>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub log_file: String,
    /// DEBUG, INFO, WARN, ERROR
    #[serde(rename = "log_level")]
    pub log_level: String,
    /// bytes
    #[serde(rename = "max_file_size")]
    pub max_file_size: i64,
    /// bytes/characters for commit diff chunking
    #[serde(rename = "max_delta_size")]
    pub max_delta_size: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored_dirs: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored_files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supported_extensions: Vec<String>,
    #[serde(rename = "logs_root")]
    pub logs_root: String,
    #[serde(skip_serializing_if = "git_tokens_is_empty")]
    pub git_tokens: HashMap<String, String>,
    pub smtp: SMTPConfig,
    #[serde(rename = "log_ingestion")]
    pub log_ingestion: LogIngestionConfig,
    pub memory: MemoryConfig,
    #[serde(rename = "world_state")]
    pub world_state: WorldStateConfig,
    #[serde(rename = "search")]
    pub search: SearchConfig,
    /// E16 — durable task store knobs (`tasks.*`).
    pub tasks: TasksConfig,
    /// F17 — opt-in OpenTelemetry OTLP span export (`telemetry.*`). The
    /// feature `otel` is required for the exporter to be compiled in.
    pub telemetry: ibis_logger::TelemetryConfig,
    /// G20 — per-host harness profiles (`harness.*`). Default = current
    /// behavior (no hidden groups, sampling `auto`).
    pub harness: HarnessConfig,
    /// WQ-13 B6.2 - project-identity knobs (`identity.*`). Default = the B5
    /// behaviour (`identity.continuation.resolve = task`).
    pub identity: IdentityConfig,
    /// WQ-14 T0.1 - product telemetry (`health.*`). Default: enabled with
    /// `advice.mode=auto_safe` (owner decision D3); inert until the collector
    /// reads it.
    pub health: HealthConfig,
    /// True if a config file was successfully loaded (not serialized).
    #[serde(skip)]
    pub config_loaded: bool,
    /// Path to the file that was loaded (not serialized).
    #[serde(skip)]
    pub config_path: String,
    /// Opened folder / IBIS_WORKSPACE / -workspace (not serialized).
    #[serde(skip)]
    pub workspace: String,
}

fn git_tokens_is_empty(m: &HashMap<String, String>) -> bool {
    m.is_empty()
}

impl Default for SMTPConfig {
    fn default() -> Self {
        SMTPConfig {
            enabled: false,
            host: String::new(),
            port: 0,
            user: String::new(),
            password: String::new(),
            from: String::new(),
            to: String::new(),
            encryption: "none".into(),
            aggregation_window: "1h".into(),
            emergency_severity_threshold: 9,
        }
    }
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        EmbeddingConfig {
            provider: "ollama".into(),
            model: "nomic-embed-text".into(),
            url: "http://127.0.0.1:11434".into(),
            auto_start: true,
            auto_update: true,
            // B6: opt-in L2 disk cache — off by default.
            disk_cache: false,
            disk_cache_ttl_secs: 30 * 24 * 60 * 60,
            // WQ-8: legacy path by default; dimensions are authoritative once
            // an endpoint is selected.
            endpoint: String::new(),
            dimensions: DEFAULT_EMBEDDING_DIMENSIONS,
        }
    }
}

impl Default for RoutingConfig {
    fn default() -> Self {
        RoutingConfig {
            mode: "auto".into(),
            local_provider: "ollama".into(),
            cloud_provider: "auto".into(),
            cloud_fallback_order: vec!["gemini", "openai_compat", "claude"]
                .into_iter()
                .map(String::from)
                .collect(),
            use_cloud_when_no_gpu: true,
            local_timeout_ms: 120_000,
        }
    }
}

impl Default for ReasoningConfig {
    fn default() -> Self {
        ReasoningConfig {
            provider: "hybrid".into(),
            model: "auto".into(),
            keys: Vec::new(),
            context_only_fallback: true,
            always_smallest_local: false,
            use_ide_provided_models: false,
            routing: RoutingConfig::default(),
            model_overrides: HashMap::from([
                ("S".into(), "granite4.1:3b".into()),
                ("M".into(), "qwen2.5-coder:7b".into()),
                ("L".into(), "gemma4:12b".into()),
                ("XL".into(), "muse-glimmer".into()),
            ]),
            clouds: CloudsConfig::default(),
        }
    }
}

impl Default for CloudsConfig {
    fn default() -> Self {
        CloudsConfig {
            gemini: GeminiCloudConfig::default(),
            openai_compat: OpenAICompatCloudConfig {
                base_url: "https://api.openai.com/v1".into(),
                model: "gpt-4.1".into(),
                ..Default::default()
            },
            claude: ClaudeCloudConfig {
                model: "claude-sonnet-4".into(),
                ..Default::default()
            },
        }
    }
}

fn default_ignored_dirs() -> Vec<String> {
    vec![
        ".git",
        "node_modules",
        "bin",
        "obj",
        "vendor",
        ".idea",
        ".vscode",
        "dist",
        "build",
        "coverage",
        "target",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn default_ignored_files() -> Vec<String> {
    vec![
        "package-lock.json",
        "yarn.lock",
        "go.sum",
        "go.mod",
        "Gemfile.lock",
        "pnpm-lock.yaml",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn default_supported_extensions() -> Vec<String> {
    vec![
        ".go", ".py", ".js", ".ts", ".tsx", ".jsx", ".md", ".cs", ".java", ".cpp", ".h", ".c",
        ".html", ".htm", ".css", ".scss", ".sql", ".vue", ".jsp", ".erb", ".ejs", ".svelte",
        ".astro", ".php", ".rb",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Shipped defaults ( Load).
pub fn default_config() -> Config {
    Config::default()
}

// ---------------------------------------------------------------------------
// WQ-14 T0.1 - product health config (`health.*`)
// ---------------------------------------------------------------------------

fn clamp_u64_config(
    value: u64,
    min: u64,
    max: u64,
    field: &str,
    warnings: &mut Vec<String>,
) -> u64 {
    let clamped = value.clamp(min, max);
    if clamped != value {
        warnings.push(format!("{field}: {value} out of range, using {clamped}"));
    }
    clamped
}

fn clamp_u32_config(
    value: u32,
    min: u32,
    max: u32,
    field: &str,
    warnings: &mut Vec<String>,
) -> u32 {
    let clamped = value.clamp(min, max);
    if clamped != value {
        warnings.push(format!("{field}: {value} out of range, using {clamped}"));
    }
    clamped
}

/// WQ-14 product telemetry (`health.*`). Additive and inert until the
/// collector/advice tasks read it. `enabled=true` and `advice.mode=auto_safe`
/// are the owner decision D3; the rollback levers are `enabled=false`,
/// `advice.mode=off` and `advice.dry_run=true`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HealthConfig {
    /// Master switch: `false` stops the collector and every surface write.
    pub enabled: bool,
    /// Light probe cadence (clamped 30..=3600 s).
    pub light_secs: u64,
    /// Full probe cadence (clamped 300..=86400 s).
    pub full_secs: u64,
    /// Rollup cadence (clamped 3600..=604800 s).
    pub rollup_secs: u64,
    /// `metric_sample` retention (clamped 7..=365 days).
    pub retention_days: u32,
    /// `health_snapshot` retention (clamped 1..=90 days).
    pub snapshot_retention_days: u32,
    /// Per-query probe timeout (clamped 250..=10000 ms).
    pub query_timeout_ms: u64,
    /// Project cap for full probes (clamped 1..=200).
    pub max_projects: u32,
    pub advice: HealthAdviceConfig,
    pub notify: HealthNotifyConfig,
}

impl Default for HealthConfig {
    fn default() -> Self {
        HealthConfig {
            enabled: true,
            light_secs: 60,
            full_secs: 900,
            rollup_secs: 86_400,
            retention_days: 30,
            snapshot_retention_days: 7,
            query_timeout_ms: 2_000,
            max_projects: 50,
            advice: HealthAdviceConfig::default(),
            notify: HealthNotifyConfig::default(),
        }
    }
}

impl HealthConfig {
    /// Applies the documented clamps and enum fallbacks, returning the
    /// effective config plus one warning per changed value. A stock config is
    /// unchanged. Unknown `advice.mode` degrades to `advise` (never to
    /// `auto_safe`), so a typo cannot enable automatic actions.
    pub fn resolve(&self) -> (HealthConfig, Vec<String>) {
        let mut warnings = Vec::new();
        let mut out = self.clone();

        out.light_secs = clamp_u64_config(
            self.light_secs,
            30,
            3_600,
            "health.light_secs",
            &mut warnings,
        );
        out.full_secs = clamp_u64_config(
            self.full_secs,
            300,
            86_400,
            "health.full_secs",
            &mut warnings,
        );
        out.rollup_secs = clamp_u64_config(
            self.rollup_secs,
            3_600,
            604_800,
            "health.rollup_secs",
            &mut warnings,
        );
        out.retention_days = clamp_u32_config(
            self.retention_days,
            7,
            365,
            "health.retention_days",
            &mut warnings,
        );
        out.snapshot_retention_days = clamp_u32_config(
            self.snapshot_retention_days,
            1,
            90,
            "health.snapshot_retention_days",
            &mut warnings,
        );
        out.query_timeout_ms = clamp_u64_config(
            self.query_timeout_ms,
            250,
            10_000,
            "health.query_timeout_ms",
            &mut warnings,
        );
        out.max_projects = clamp_u32_config(
            self.max_projects,
            1,
            200,
            "health.max_projects",
            &mut warnings,
        );

        let (mode, mut mode_warnings) = self.advice.resolved_mode();
        out.advice.mode = mode.as_str().to_string();
        warnings.append(&mut mode_warnings);
        out.advice.cooldown_secs = clamp_u64_config(
            self.advice.cooldown_secs,
            60,
            86_400,
            "health.advice.cooldown_secs",
            &mut warnings,
        );
        out.advice.max_per_day = clamp_u32_config(
            self.advice.max_per_day,
            1,
            1_000,
            "health.advice.max_per_day",
            &mut warnings,
        );
        out.advice.auto_ingest_max_per_day = clamp_u32_config(
            self.advice.auto_ingest_max_per_day,
            0,
            100,
            "health.advice.auto_ingest_max_per_day",
            &mut warnings,
        );

        let (severity, mut severity_warnings) = self.notify.resolved_footer_severity();
        out.notify.footer_severity = severity.as_str().to_string();
        warnings.append(&mut severity_warnings);

        (out, warnings)
    }
}

/// `health.advice.*` (WQ-14 spec section 11).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HealthAdviceConfig {
    /// `off` | `advise` | `auto_safe` (default). Unknown values degrade to
    /// `advise` with a warning.
    pub mode: String,
    /// When true, actions are only logged with their plan.
    pub dry_run: bool,
    /// Per-rule cooldown (clamped 60..=86400 s).
    pub cooldown_secs: u64,
    /// Global advice budget per day (clamped 1..=1000).
    pub max_per_day: u32,
    /// Allow the `incremental_ingest` auto-safe action.
    pub auto_ingest: bool,
    /// Daily incremental-ingest cap (clamped 0..=100).
    pub auto_ingest_max_per_day: u32,
    /// Per-rule overrides keyed by `AdviceRuleId`.
    pub rules: BTreeMap<String, HealthAdviceRuleOverride>,
}

impl Default for HealthAdviceConfig {
    fn default() -> Self {
        HealthAdviceConfig {
            mode: HealthAdviceMode::AutoSafe.as_str().to_string(),
            dry_run: false,
            cooldown_secs: 3_600,
            max_per_day: 20,
            auto_ingest: true,
            auto_ingest_max_per_day: 3,
            rules: BTreeMap::new(),
        }
    }
}

impl HealthAdviceConfig {
    pub fn resolved_mode(&self) -> (HealthAdviceMode, Vec<String>) {
        match HealthAdviceMode::parse(&self.mode) {
            Some(mode) => (mode, Vec::new()),
            None => (
                HealthAdviceMode::Advise,
                vec![format!(
                    "health.advice.mode: '{}' unknown, using advise",
                    self.mode
                )],
            ),
        }
    }
}

/// Per-rule override; every field is optional so the shipped defaults stay in
/// `rules.rs` and only deviations live in config (D6: rules are data).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HealthAdviceRuleOverride {
    pub enabled: Option<bool>,
    /// `off` | `advise` | `auto_safe` for this rule.
    pub mode: Option<String>,
    pub cooldown_secs: Option<u64>,
    pub max_per_day: Option<u32>,
    /// Trigger threshold override (metric-specific).
    pub trigger: Option<f64>,
    /// Clear threshold override (hysteresis).
    pub clear: Option<f64>,
}

/// `health.notify.*` (WQ-14 D8: notifications are client-mediated).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HealthNotifyConfig {
    pub resource: bool,
    pub session_start: bool,
    pub tool_footer: bool,
    /// Minimum severity for the tool footer (`info` | `warn` | `error`).
    pub footer_severity: String,
}

impl Default for HealthNotifyConfig {
    fn default() -> Self {
        HealthNotifyConfig {
            resource: true,
            session_start: true,
            tool_footer: true,
            footer_severity: Severity::Error.as_str().to_string(),
        }
    }
}

impl HealthNotifyConfig {
    pub fn resolved_footer_severity(&self) -> (Severity, Vec<String>) {
        match Severity::parse(&self.footer_severity) {
            Some(severity) => (severity, Vec::new()),
            None => (
                Severity::Error,
                vec![format!(
                    "health.notify.footer_severity: '{}' unknown, using error",
                    self.footer_severity
                )],
            ),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: 3030,
            mode: "sse".into(),
            db_url: DEFAULT_DB_URL.into(),
            db_namespace: "ibis".into(),
            db_database: "analysis".into(),
            db_user: "root".into(),
            db_password: "root".into(),
            db: DbConfig::default(),
            runtime: RuntimeConfig::default(),
            ai: AIConfig {
                embedding: EmbeddingConfig {
                    provider: "ollama".into(),
                    model: "nomic-embed-text".into(),
                    url: "http://127.0.0.1:11434".into(),
                    auto_start: true,
                    auto_update: true,
                    // B6: opt-in L2 disk cache — off by default.
                    disk_cache: false,
                    disk_cache_ttl_secs: 30 * 24 * 60 * 60,
                    endpoint: String::new(),
                    dimensions: DEFAULT_EMBEDDING_DIMENSIONS,
                },
                reasoning: ReasoningConfig {
                    provider: "hybrid".into(),
                    model: "auto".into(),
                    context_only_fallback: true,
                    routing: RoutingConfig {
                        mode: "auto".into(),
                        local_provider: "ollama".into(),
                        cloud_provider: "auto".into(),
                        cloud_fallback_order: vec!["gemini", "openai_compat", "claude"]
                            .into_iter()
                            .map(String::from)
                            .collect(),
                        use_cloud_when_no_gpu: true,
                        local_timeout_ms: 120_000,
                    },
                    model_overrides: HashMap::from([
                        ("S".into(), "granite4.1:3b".into()),
                        ("M".into(), "qwen2.5-coder:7b".into()),
                        ("L".into(), "gemma4:12b".into()),
                        ("XL".into(), "muse-glimmer".into()),
                    ]),
                    clouds: CloudsConfig {
                        openai_compat: OpenAICompatCloudConfig {
                            base_url: "https://api.openai.com/v1".into(),
                            model: "gpt-4.1".into(),
                            ..Default::default()
                        },
                        claude: ClaudeCloudConfig {
                            model: "claude-sonnet-4".into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                },
                // WQ-8: empty until the user configures endpoints/backends;
                // legacy configs keep working through the legacy path.
                endpoints: BTreeMap::new(),
                agent_backends: BTreeMap::new(),
                consolidation: ConsolidationConfig::default(),
                decide: DecideConfig::default(),
                response_cache: ResponseCacheConfig::default(),
                observations: ObservationsConfig::default(),
            },
            gemini_default_rpm: 100,
            redmine_concurrency: 10,
            code_concurrency: 5,
            db_timeout: 300,
            db_data_path: "db".into(),
            discovery_root: ".".into(),
            poll_interval: 300,
            logs_root: "./logs".into(),
            auto_scan: true,
            log_level: "INFO".into(),
            db_auto_update: true,
            max_file_size: 10 * 1024 * 1024,
            max_delta_size: 8000,
            ignored_dirs: default_ignored_dirs(),
            ignored_files: default_ignored_files(),
            supported_extensions: default_supported_extensions(),
            smtp: SMTPConfig {
                enabled: false,
                encryption: "none".into(),
                aggregation_window: "1h".into(),
                emergency_severity_threshold: 9,
                ..Default::default()
            },
            log_ingestion: LogIngestionConfig::default(),
            memory: MemoryConfig::default(),
            world_state: WorldStateConfig::default(),
            search: SearchConfig::default(),
            tasks: TasksConfig::default(),
            telemetry: ibis_logger::TelemetryConfig::default(),
            harness: HarnessConfig::default(),
            identity: IdentityConfig::default(),
            health: HealthConfig::default(),
            bind_address: String::new(),
            runtime_mode: String::new(),
            gemini_keys: Vec::new(),
            redmine_url: String::new(),
            redmine_key: String::new(),
            git_repos: Vec::new(),
            projects: Vec::new(),
            log_file: String::new(),
            git_tokens: HashMap::new(),
            config_loaded: false,
            config_path: String::new(),
            workspace: String::new(),
        }
    }
}

/// host:port for the HTTP listener. Empty bind_address keeps `:port`
/// (all interfaces) unless runtime_mode is set:
/// personal/plugin → 127.0.0.1, server → 0.0.0.0.
impl Config {
    pub fn listen_addr(&self) -> String {
        let mut host = self.bind_address.trim().to_string();
        if host.is_empty() {
            host = match self.runtime_mode.trim().to_lowercase().as_str() {
                "personal" | "plugin" => "127.0.0.1".to_string(),
                "server" => "0.0.0.0".to_string(),
                _ => String::new(),
            };
        }
        join_host_port(&host, self.port)
    }

    /// URL advertised in discovery (loopback for wildcard binds).
    pub fn public_base_url(&self) -> String {
        let mut host = split_host_port(&self.listen_addr()).unwrap_or_default();
        if host.is_empty() || host == "0.0.0.0" || host == "::" {
            host = "127.0.0.1".to_string();
        }
        format!("http://{}", join_host_port(&host, self.port))
    }

    /// WQ-10 T2.3: resolves a project argument to its configured semantic
    /// `key`. Matching is by key, display name or working-path basename (in
    /// that order); an unknown argument is returned unchanged so legacy
    /// callers keep the name identity. The value is not sanitized here — the
    /// record-id helper in `ibis_db::ids` does that.
    pub fn project_key(&self, project: &str) -> String {
        let want = project.trim();
        if want.is_empty() {
            return String::new();
        }
        for p in &self.projects {
            let key = p.key.trim();
            let name = p.name.trim();
            let base = std::path::Path::new(p.working_repo_path.trim())
                .file_name()
                .map(|value| value.to_string_lossy().trim().to_string())
                .unwrap_or_default();
            let matches = (!key.is_empty() && key.eq_ignore_ascii_case(want))
                || (!name.is_empty() && name.eq_ignore_ascii_case(want))
                || (!base.is_empty() && base.eq_ignore_ascii_case(want));
            if matches {
                return if key.is_empty() {
                    name.to_string()
                } else {
                    key.to_string()
                };
            }
        }
        want.to_string()
    }

    pub fn get_git_token(&self, origin_url: &str) -> String {
        for (prefix, token) in self.git_tokens.iter() {
            if prefix != "*" && prefix != "default" && origin_url.contains(prefix.as_str()) {
                return token.clone();
            }
        }
        if let Some(token) = self.git_tokens.get("*") {
            return token.clone();
        }
        if let Some(token) = self.git_tokens.get("default") {
            return token.clone();
        }
        String::new()
    }

    pub fn is_plugin(&self) -> bool {
        is_plugin_runtime(&self.runtime_mode)
    }

    pub fn live_workspace(&self) -> bool {
        is_live_runtime(&self.runtime_mode)
    }
}

/// net.JoinHostPort equivalent: brackets IPv6 literals.
pub fn join_host_port(host: &str, port: i64) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// net.SplitHostPort equivalent for the shapes listen_addr produces.
pub fn split_host_port(addr: &str) -> Option<String> {
    let trimmed = addr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        return Some(host.to_string());
    }
    let idx = trimmed.rfind(':')?;
    if idx == 0 {
        return Some(String::new());
    }
    Some(trimmed[..idx].to_string())
}

/// Lowercased runtime_mode (personal/server/plugin) or empty.
pub fn normalize_runtime_mode(mode: &str) -> String {
    mode.trim().to_lowercase()
}

/// True for personal and plugin (working tree in place, no destructive git).
pub fn is_live_runtime(mode: &str) -> bool {
    matches!(normalize_runtime_mode(mode).as_str(), "personal" | "plugin")
}

/// True when runtime_mode is plugin.
pub fn is_plugin_runtime(mode: &str) -> bool {
    normalize_runtime_mode(mode) == "plugin"
}

/// Isolated data directory for a runtime. IBIS_DATA_DIR overrides.
/// Plugin default: %LOCALAPPDATA%\ibis\plugin (or the user config
/// dir on non-Windows).
pub fn data_dir(runtime: &str) -> String {
    if let Ok(v) = std::env::var("IBIS_DATA_DIR") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return v;
        }
    }
    let mut base = std::env::var("LOCALAPPDATA")
        .unwrap_or_default()
        .trim()
        .to_string();
    if base.is_empty() {
        base = user_config_dir().unwrap_or_else(|| std::env::temp_dir().display().to_string());
    }
    let mut name = normalize_runtime_mode(runtime);
    if name.is_empty() {
        name = "plugin".into();
    }
    Path::new(&base)
        .join("ibis")
        .join(name)
        .display()
        .to_string()
}

/// The personal HTTP daemon publishes its loopback MCP endpoint in this
/// well-known file (`data_dir("personal")/daemon.json`) so CLI hooks resolve
/// the port the daemon actually bound instead of defaulting to 3030 or reading
/// a `config.json` from the process CWD.
pub const DAEMON_DISCOVERY_FILE: &str = "daemon.json";
/// Schema version of [`DaemonEndpoint`].
pub const DAEMON_DISCOVERY_VERSION: u32 = 1;

/// Discovery record written by the personal daemon at startup and removed on
/// graceful shutdown. A stale record is harmless: callers probe the URL before
/// using it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonEndpoint {
    pub version: u32,
    pub url: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub runtime_mode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
}

impl DaemonEndpoint {
    /// A record is usable only with the current schema and a loopback HTTP URL.
    pub fn is_valid(&self) -> bool {
        self.version == DAEMON_DISCOVERY_VERSION
            && !self.url.trim().is_empty()
            && (self.url.starts_with("http://127.0.0.1:")
                || self.url.starts_with("http://localhost:")
                || self.url.starts_with("http://[::1]:"))
    }
}

/// Path of the personal daemon discovery record.
pub fn daemon_discovery_path() -> PathBuf {
    Path::new(&data_dir("personal")).join(DAEMON_DISCOVERY_FILE)
}

/// Reads the personal daemon discovery record, if present and valid.
pub fn read_daemon_endpoint() -> Option<DaemonEndpoint> {
    read_daemon_endpoint_from(&daemon_discovery_path())
}

/// Testable seam for [`read_daemon_endpoint`].
pub fn read_daemon_endpoint_from(path: &Path) -> Option<DaemonEndpoint> {
    let raw = std::fs::read_to_string(path).ok()?;
    let endpoint: DaemonEndpoint = serde_json::from_str(&raw).ok()?;
    endpoint.is_valid().then_some(endpoint)
}

/// Writes the discovery record atomically (temp file + rename).
pub fn write_daemon_endpoint(endpoint: &DaemonEndpoint) -> std::io::Result<()> {
    let path = daemon_discovery_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string(endpoint).map_err(std::io::Error::other)?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, body)?;
    std::fs::rename(&temp, &path)
}

/// Removes the discovery record only when it still belongs to `pid` (a newer
/// daemon may have replaced it while this one was shutting down).
pub fn remove_daemon_endpoint(pid: u32) {
    let path = daemon_discovery_path();
    if read_daemon_endpoint_from(&path).is_some_and(|endpoint| endpoint.pid == pid) {
        let _ = std::fs::remove_file(path);
    }
}

/// WQ-12 F2: the plugin child publishes its loopback MCP bridge in a
/// per-process file under the plugin data directory. The CLI scans the prefix
/// so several IDE windows can coexist; a stale file is ignored when the
/// endpoint no longer answers.
pub const MCP_BRIDGE_FILE_PREFIX: &str = "mcp-bridge-";
/// Schema version of [`McpBridgeEndpoint`].
pub const MCP_BRIDGE_VERSION: u32 = 1;

/// Discovery record for the plugin child's loopback Streamable HTTP MCP
/// bridge (WQ-12 F2). The token is a per-process secret sent as
/// `Authorization: Bearer <token>`; the file lives in the user's plugin data
/// directory and is never committed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpBridgeEndpoint {
    pub version: u32,
    pub url: String,
    pub token: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
}

impl McpBridgeEndpoint {
    /// A record is usable only with the current schema, a loopback HTTP URL,
    /// and a non-empty token.
    pub fn is_valid(&self) -> bool {
        self.version == MCP_BRIDGE_VERSION
            && !self.token.trim().is_empty()
            && (self.url.starts_with("http://127.0.0.1:")
                || self.url.starts_with("http://localhost:")
                || self.url.starts_with("http://[::1]:"))
    }
}

/// Path of the bridge file for one process.
pub fn mcp_bridge_path(dir: &str, pid: u32) -> String {
    Path::new(dir)
        .join(format!("{MCP_BRIDGE_FILE_PREFIX}{pid}.json"))
        .display()
        .to_string()
}

/// Reads every valid bridge record from the plugin data directory.
pub fn read_plugin_bridge_endpoints() -> Vec<McpBridgeEndpoint> {
    read_plugin_bridge_endpoints_in(&data_dir("plugin"))
}

/// Reads every valid bridge record from `dir` (the testable seam). Malformed
/// or foreign files are ignored; callers still probe the URL before use.
pub fn read_plugin_bridge_endpoints_in(dir: &str) -> Vec<McpBridgeEndpoint> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(MCP_BRIDGE_FILE_PREFIX) || !name.ends_with(".json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(endpoint) = serde_json::from_str::<McpBridgeEndpoint>(&raw) else {
            continue;
        };
        if endpoint.is_valid() {
            out.push(endpoint);
        }
    }
    out.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.pid.cmp(&b.pid))
    });
    out
}

fn user_config_dir() -> Option<String> {
    #[cfg(windows)]
    {
        std::env::var("APPDATA")
            .ok()
            .filter(|s| !s.trim().is_empty())
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return Some(xdg);
            }
        }
        std::env::var("HOME")
            .ok()
            .map(|h| Path::new(&h).join(".config").display().to_string())
    }
}

fn env_looks_like_plugin() -> bool {
    is_plugin_runtime(&std::env::var("RUNTIME_MODE").unwrap_or_default())
}

fn plugin_config_search_paths() -> Vec<String> {
    vec![Path::new(&data_dir("plugin"))
        .join("config.json")
        .display()
        .to_string()]
}

fn to_slash(p: &str) -> String {
    p.replace('\\', "/")
}

fn is_default_relative(path: &str, def: &str) -> bool {
    let p = to_slash(path.trim());
    let d = to_slash(def.trim());
    if p.is_empty() {
        return true;
    }
    p.eq_ignore_ascii_case(&d) || p.eq_ignore_ascii_case(d.strip_prefix("./").unwrap_or(&d))
}

fn is_default_db_url(url: &str) -> bool {
    let u = url.trim();
    u.is_empty()
        || u.eq_ignore_ascii_case(DEFAULT_DB_URL)
        || u.eq_ignore_ascii_case(DEFAULT_LOOPBACK_DB_URL)
}

fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
}

fn is_plugin_default_under_exe(path: &str, leaf: &str) -> bool {
    let path = path.trim();
    if path.is_empty() {
        return false;
    }
    let Some(exe_dir) = current_exe_dir() else {
        return false;
    };
    let want = clean_path(&exe_dir.join(leaf));
    clean_path(Path::new(path)).eq_ignore_ascii_case(&want)
}

/// Remaps default relative data paths into the plugin data dir so a Cursor
/// child does not share SurrealDB or logs with a personal install.
pub fn apply_plugin_isolation(cfg: &mut Config) {
    if !cfg.is_plugin() {
        return;
    }
    let dir = data_dir("plugin");
    let _ = std::fs::create_dir_all(&dir);

    if is_default_relative(&cfg.db_data_path, DEFAULT_DB_DATA_PATH)
        || is_plugin_default_under_exe(&cfg.db_data_path, DEFAULT_DB_DATA_PATH)
    {
        cfg.db_data_path = Path::new(&dir).join("db").display().to_string();
    }
    if is_default_relative(&cfg.logs_root, DEFAULT_LOGS_ROOT)
        || is_plugin_default_under_exe(&cfg.logs_root, "logs")
    {
        cfg.logs_root = Path::new(&dir).join("logs").display().to_string();
    }
    if cfg.log_file.is_empty()
        || is_default_relative(&cfg.log_file, "./server.log")
        || is_default_relative(&cfg.log_file, "server.log")
        || is_plugin_default_under_exe(&cfg.log_file, "server.log")
    {
        cfg.log_file = Path::new(&dir)
            .join(DEFAULT_PLUGIN_LOG_FILE)
            .display()
            .to_string();
    }
    if is_default_db_url(&cfg.db_url) {
        cfg.db_url = DEFAULT_PLUGIN_DB_URL.into();
    }
}

/// Scenario: filepath.Join + filepath.Clean equivalent for resolve_path results:
/// drops "." components and redundant separators, keeps base on ".".
pub fn clean_path(p: &Path) -> String {
    let sep = std::path::MAIN_SEPARATOR;
    let mut s = String::new();
    for comp in p.components() {
        match comp {
            std::path::Component::Prefix(pre) => {
                s.push_str(&pre.as_os_str().to_string_lossy());
            }
            std::path::Component::RootDir => {
                if !s.ends_with(sep) {
                    s.push(sep);
                }
            }
            std::path::Component::ParentDir => {
                if !s.is_empty() && !s.ends_with(sep) {
                    s.push(sep);
                }
                s.push_str("..");
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => {
                if !s.is_empty() && !s.ends_with(sep) {
                    s.push(sep);
                }
                s.push_str(&part.to_string_lossy());
            }
        }
    }
    if s.is_empty() {
        ".".to_string()
    } else {
        s
    }
}

/// Custom absolute path check for cross-platform robustness (e.g. D:\path on non-Windows).
fn is_windows_drive_path_str(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn resolve_path(base_dir: &str, path: &str) -> String {
    let is_unix_abs = path.starts_with('/');
    if path.is_empty()
        || is_windows_drive_path_str(path)
        || is_unix_abs
        || Path::new(path).is_absolute()
    {
        return path.to_string();
    }
    let joined = Path::new(base_dir).join(path);
    clean_path(&joined)
}

/// Finalizes paths for service mode: resolve relative paths against the
/// executable directory instead of CWD. Plugin mode uses the isolated
/// user-data directory instead.
fn finalize_config_paths(cfg: &mut Config) {
    let plugin = cfg.is_plugin() || env_looks_like_plugin();
    let base: Option<String> = if plugin {
        let dir = data_dir("plugin");
        let _ = std::fs::create_dir_all(&dir);
        Some(dir)
    } else {
        current_exe_dir().map(|d| d.display().to_string())
    };
    let Some(base) = base else { return };
    cfg.db_data_path = resolve_path(&base, &cfg.db_data_path);
    cfg.discovery_root = resolve_path(&base, &cfg.discovery_root);
    cfg.logs_root = resolve_path(&base, &cfg.logs_root);
    if !cfg.log_file.is_empty() {
        cfg.log_file = resolve_path(&base, &cfg.log_file);
    }
    for p in cfg.projects.iter_mut() {
        if !p.working_repo_path.is_empty() {
            p.working_repo_path = resolve_path(&base, &p.working_repo_path);
        }
    }
}

impl Config {
    /// Configuration loaded from Defaults + File + Env, searching the optional
    /// config paths (empty = default search).
    pub fn load() -> Config {
        Self::load_from(&[])
    }

    /// `Load(paths...)` — search exactly these paths when non-empty.
    pub fn load_from(paths: &[String]) -> Config {
        let mut cfg = default_config();

        let mut search_paths: Vec<String> = paths.to_vec();
        if search_paths.is_empty() {
            if env_looks_like_plugin() {
                // Do not load a personal install's config.json from CWD or next to the exe.
                search_paths = plugin_config_search_paths();
            } else {
                search_paths.push("config.json".into());
                // Running as a service: the CWD might be wrong; try next to the executable.
                if let Some(exe_dir) = current_exe_dir() {
                    search_paths.push(exe_dir.join("config.json").display().to_string());
                }
            }
        }

        for p in &search_paths {
            if let Ok(contents) = std::fs::read_to_string(p) {
                match serde_json::from_str::<Config>(&contents) {
                    Ok(parsed) => {
                        cfg = parsed;
                        cfg.config_loaded = true;
                        cfg.config_path = std::fs::canonicalize(p)
                            .map(|c| c.display().to_string())
                            .unwrap_or_else(|_| p.clone());
                        break;
                    }
                    Err(err) => {
                        // Found a file but it's invalid. Print to stderr because
                        // the logger isn't initialized yet.
                        let mut stderr = std::io::stderr();
                        let _ = writeln!(stderr, "Error parsing config file {p}: {err}");
                    }
                }
            }
        }

        // Env overrides (highest priority before CLI flags).
        if let Some(v) = env_parse::<i64>("PORT") {
            cfg.port = v;
        }
        if let Some(v) = env_str("KNOWLEDGE_MODE") {
            cfg.mode = v;
        }
        if let Some(v) = env_str("MODE") {
            cfg.mode = v;
        }
        if let Some(v) = env_str("RUNTIME_MODE") {
            cfg.runtime_mode = v;
        }
        if let Some(v) = env_str("BIND_ADDRESS") {
            cfg.bind_address = v;
        }
        if let Some(v) = env_str("IBIS_WORKSPACE") {
            cfg.workspace = v;
        }

        // DB
        if let Some(v) = env_str("SURREAL_URL") {
            cfg.db_url = v;
        }
        if let Some(v) = env_str("SURREAL_NS") {
            cfg.db_namespace = v;
        }
        if let Some(v) = env_str("SURREAL_DB") {
            cfg.db_database = v;
        }
        if let Some(v) = env_str("SURREAL_USER") {
            cfg.db_user = v;
        }
        if let Some(v) = env_str("SURREAL_PASS") {
            cfg.db_password = v;
        }

        // WQ-10 T0.2: topology env overrides fill only default values. A file
        // value equal to the default is indistinguishable from an omitted key
        // and is overridden; an explicit non-default value (including an empty
        // duties list) wins. Unknown values warn and keep the current value;
        // boot never fails.
        if let Some(v) = env_str("DB_MODE") {
            if is_empty_or_default(&cfg.db.mode, DB_MODE_EMBEDDED) {
                match DbMode::parse(&v) {
                    Some(mode) => cfg.db.mode = mode.as_str().to_string(),
                    None => warn_config(&format!(
                        "ignoring DB_MODE={v:?}: expected \"embedded\" or \"remote\""
                    )),
                }
            }
        }
        if let Some(v) = env_str("RUNTIME_ROLE") {
            if is_empty_or_default(&cfg.runtime.role, RUNTIME_ROLE_ALL) {
                match RuntimeRole::parse(&v) {
                    Some(role) => cfg.runtime.role = role.as_str().to_string(),
                    None => warn_config(&format!(
                        "ignoring RUNTIME_ROLE={v:?}: expected mcp, ingest, worker, all or auto"
                    )),
                }
            }
        }
        if let Some(v) = env_str("RUNTIME_DUTIES") {
            // An explicit empty list is a user choice ("no duties"); only the
            // omitted/default five are filled from the environment.
            if cfg.runtime.worker.duties == default_runtime_duties() {
                let raw: Vec<String> = v.split(',').map(|part| part.trim().to_string()).collect();
                let (duties, warnings) = resolve_known_names(
                    &raw,
                    &RUNTIME_DUTIES,
                    "RUNTIME_DUTIES",
                    &default_runtime_duties(),
                );
                for warning in warnings {
                    warn_config(&warning);
                }
                cfg.runtime.worker.duties = duties;
            }
        }

        // AI
        if let Some(rpm) = env_parse::<i64>("KNOWLEDGE_RPM") {
            cfg.gemini_default_rpm = rpm;
            for k in cfg.ai.reasoning.keys.iter_mut() {
                k.rpm = rpm;
            }
        }

        if let Some(v) = env_str("EMBEDDING_PROVIDER") {
            cfg.ai.embedding.provider = v;
        }
        if let Some(v) = env_str("EMBEDDING_MODEL") {
            cfg.ai.embedding.model = v;
        }
        if let Some(v) = env_str("EMBEDDING_URL") {
            cfg.ai.embedding.url = v;
        }
        if let Some(v) = env_str("REASONING_PROVIDER") {
            cfg.ai.reasoning.provider = v;
        }
        if let Some(v) = env_str("REASONING_MODEL") {
            cfg.ai.reasoning.model = v;
        }

        // Legacy fallback migration
        if !cfg.gemini_keys.is_empty() && cfg.ai.reasoning.keys.is_empty() {
            cfg.ai.reasoning.keys = cfg.gemini_keys.clone();
        } else if !cfg.ai.reasoning.keys.is_empty() && cfg.gemini_keys.is_empty() {
            cfg.gemini_keys = cfg.ai.reasoning.keys.clone();
        }

        crate::reasoning::normalize_reasoning_config(&mut cfg.ai.reasoning, cfg.gemini_default_rpm);

        // Optional ENV key overrides only when file/clouds still empty
        // (plug-and-play prefers wizard/GUI).
        if let Some(v) = env_str("GEMINI_API_KEY") {
            if !cfg.ai.reasoning.cloud_has_credentials("gemini") {
                let keys: Vec<GeminiKeyConfig> = v
                    .split(',')
                    .map(|p| p.trim())
                    .filter(|p| !p.is_empty())
                    .map(|p| GeminiKeyConfig {
                        key: p.to_string(),
                        rpm: cfg.gemini_default_rpm,
                        ..Default::default()
                    })
                    .collect();
                cfg.ai.reasoning.keys = keys.clone();
                cfg.gemini_keys = keys.clone();
                cfg.ai.reasoning.clouds.gemini.keys = keys;
            }
        }
        if let Some(v) = env_str("OPENAI_API_KEY") {
            if cfg
                .ai
                .reasoning
                .clouds
                .openai_compat
                .api_key
                .trim()
                .is_empty()
            {
                cfg.ai.reasoning.clouds.openai_compat.api_key = v;
            }
        }
        if let Some(v) = env_str("OPENAI_BASE_URL") {
            cfg.ai.reasoning.clouds.openai_compat.base_url = v;
        }
        if let Some(v) = env_str("ANTHROPIC_API_KEY") {
            if cfg.ai.reasoning.clouds.claude.api_key.trim().is_empty() {
                cfg.ai.reasoning.clouds.claude.api_key = v;
            }
        }

        // WQ-8 (contracts §2.7): migrate the legacy cloud/embedding
        // configuration into the in-memory `ai.endpoints` registry. Runs after
        // `normalize_reasoning_config` and after the env credential/base-url
        // fills so the migrated view matches the legacy resolution; the legacy
        // fields stay readable forever and the call is idempotent.
        crate::reasoning::normalize_ai_config(&mut cfg);

        // Legacy REDMINE_URL/REDMINE_API_KEY environment fallbacks intentionally
        // removed. Ticketing providers are configured via config/ticketing_config.json.
        if let Some(v) = env_parse::<i64>("REDMINE_CONCURRENCY") {
            cfg.redmine_concurrency = v;
        }
        if let Some(v) = env_parse::<i64>("CODE_CONCURRENCY") {
            cfg.code_concurrency = v;
        }
        if let Some(v) = env_parse::<i64>("DB_TIMEOUT") {
            cfg.db_timeout = v;
        }

        // Discovery
        if let Some(v) = env_str("DISCOVERY_ROOT") {
            cfg.discovery_root = v;
        }
        if let Some(v) = env_str("LOGS_ROOT") {
            cfg.logs_root = v;
        }
        if std::env::var("AUTO_SCAN").unwrap_or_default() == "true" {
            cfg.auto_scan = true;
        }
        if let Some(v) = env_str("GIT_TOKEN") {
            cfg.git_tokens.insert("*".into(), v);
        }
        if let Some(v) = env_str("LOG_FILE") {
            cfg.log_file = v;
        }
        if let Some(v) = env_str("LOG_LEVEL") {
            cfg.log_level = v.to_uppercase();
        }
        if let Ok(v) = std::env::var("DB_AUTO_UPDATE") {
            cfg.db_auto_update = v == "true";
        }

        // Memory claims (F4 §B.7): the VSIX knob `ibis.claims.personalMode`
        // reaches spawned children and `ibis start` daemons as this override.
        if let Some(v) = env_str("IBIS_CLAIMS_PERSONAL_MODE") {
            match normalize_personal_claims_level(&v) {
                Some(mode) => cfg.memory.git_store.personal_claims = mode,
                None => {
                    let mut stderr = std::io::stderr();
                    let _ = writeln!(
                        stderr,
                        "Ignoring IBIS_CLAIMS_PERSONAL_MODE={v}: expected db_only, stub, or in_repo"
                    );
                }
            }
        }

        // WQ-10 T0.2 / WQ-11 T0.2: normalize the additive blocks — unknown
        // values warn and fall back to the documented default, so a typo never
        // fails the boot. Defaults keep the pre-change behavior byte-for-byte.
        normalize_topology(&mut cfg);
        normalize_log_ingestion(&mut cfg);
        normalize_health(&mut cfg);

        if cfg.is_plugin() || env_looks_like_plugin() {
            cfg.runtime_mode = "plugin".into();
            apply_plugin_isolation(&mut cfg);
        }

        finalize_config_paths(&mut cfg);

        cfg
    }
}

fn env_str(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// True when `current` is empty or already the documented default — the
/// condition under which a topology env override may fill it.
fn is_empty_or_default(current: &str, default: &str) -> bool {
    let current = current.trim();
    current.is_empty() || current.eq_ignore_ascii_case(default)
}

/// Pre-logger warning sink: `Config::load` runs before the tracing subscriber
/// exists, so normalization diagnostics go to stderr (same pattern as the
/// config-parse and personal-claims warnings).
fn warn_config(message: &str) {
    let mut stderr = std::io::stderr();
    let _ = writeln!(stderr, "Config warning: {message}");
}

/// WQ-10 T0.2: resolves `db.*` and `runtime.*` into their normalized values.
/// Unknown values warn and fall back (`embedded` / `all` / the filtered duty
/// list); nothing fails. `db.mode=embedded`, `runtime.role=all` and the five
/// duties reproduce today's behavior, so the normalization is a no-op on a
/// stock config.
fn normalize_topology(cfg: &mut Config) {
    let (mode, warnings) = cfg.db.resolve_mode();
    cfg.db.mode = mode.as_str().to_string();
    for warning in warnings {
        warn_config(&warning);
    }

    let (role, warnings) = cfg.runtime.resolve_role();
    cfg.runtime.role = role.as_str().to_string();
    for warning in warnings {
        warn_config(&warning);
    }

    let (duties, warnings) = cfg.runtime.worker.resolve_duties();
    cfg.runtime.worker.duties = duties;
    for warning in warnings {
        warn_config(&warning);
    }

    let (capabilities, warnings) = cfg.runtime.auto.resolve_capabilities();
    cfg.runtime.auto.capabilities = capabilities;
    for warning in warnings {
        warn_config(&warning);
    }

    // WQ-10 T1.2: E16-compatible clamps; a stock 30/10 config is unchanged.
    let (lease_secs, heartbeat_secs, warnings) = cfg.runtime.leases.resolve();
    cfg.runtime.leases.lease_secs = lease_secs;
    cfg.runtime.leases.heartbeat_secs = heartbeat_secs;
    for warning in warnings {
        warn_config(&warning);
    }
}

/// WQ-11 T0.2: resolves the additive log-ingestion enums. `http.mode=sync`
/// (the legacy upload path), `spool.mode=direct` and `spool.rotate=daily` are
/// the defaults, so a stock config is unchanged; unknown values warn and fall
/// back instead of failing the boot.
fn normalize_log_ingestion(cfg: &mut Config) {
    let (mode, warnings) = cfg.log_ingestion.http.resolve_mode();
    cfg.log_ingestion.http.mode = mode.as_str().to_string();
    for warning in warnings {
        warn_config(&warning);
    }

    let (mode, warnings) = cfg.log_ingestion.spool.resolve_mode();
    cfg.log_ingestion.spool.mode = mode.as_str().to_string();
    for warning in warnings {
        warn_config(&warning);
    }

    let (rotate, warnings) = cfg.log_ingestion.spool.resolve_rotate();
    cfg.log_ingestion.spool.rotate = rotate.as_str().to_string();
    for warning in warnings {
        warn_config(&warning);
    }

    // WQ-11 T1.4: clamp the idempotency TTL and the notification claim lease.
    let (ttl, lease, warnings) = cfg.log_ingestion.coordination.resolve();
    cfg.log_ingestion.coordination.idempotency_ttl_secs = ttl;
    cfg.log_ingestion.coordination.notification_claim_lease_secs = lease;
    for warning in warnings {
        warn_config(&warning);
    }
}

/// WQ-14 T0.1: clamps the `health.*` cadences/retention and resolves the
/// `advice.mode` / `footer_severity` enums. A stock config is unchanged; an
/// unknown mode degrades to `advise` (never silently to `auto_safe`).
fn normalize_health(cfg: &mut Config) {
    let (health, warnings) = cfg.health.resolve();
    cfg.health = health;
    for warning in warnings {
        warn_config(&warning);
    }
}

/// Normalizes an `IBIS_CLAIMS_PERSONAL_MODE` value to a personal-claims
/// policy level (`db_only` | `stub` | `in_repo`, case-insensitive). Anything
/// else is rejected so a typo never silently flips the policy.
fn normalize_personal_claims_level(value: &str) -> Option<String> {
    let v = value.trim().to_lowercase();
    matches!(v.as_str(), "db_only" | "stub" | "in_repo").then_some(v)
}

fn env_parse<T: std::str::FromStr>(key: &str) -> Option<T> {
    env_str(key).and_then(|v| v.parse().ok())
}

/// Returns a Config populated with all defaults, without reading any file.
pub fn new_default_config() -> Config {
    Config::load()
}

/// Explicit `memory.projection_enabled` choice in the loaded config file, if
/// any. Profile defaults (the `--team` serve profile) must not override an
/// operator's explicit `false`; `None` means the key is absent (or the file
/// is unreadable/unparseable), so the profile default applies.
pub fn projection_explicitly_set(config_path: &str) -> Option<bool> {
    let contents = std::fs::read_to_string(config_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&contents).ok()?;
    value.get("memory")?.get("projection_enabled")?.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WQ-12 F2: the bridge discovery reader accepts only the current schema
    /// and a loopback URL, ignores malformed/foreign files, and sorts newest
    /// first.
    #[test]
    fn plugin_bridge_endpoints_are_filtered_and_sorted() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, value: serde_json::Value| {
            std::fs::write(
                dir.path().join(name),
                serde_json::to_string(&value).unwrap(),
            )
            .unwrap();
        };
        write(
            "mcp-bridge-1.json",
            serde_json::json!({
                "version": MCP_BRIDGE_VERSION,
                "url": "http://127.0.0.1:41001/mcp",
                "token": "aaaa",
                "pid": 1,
                "workspace": "C:/repo",
                "started_at": "2026-11-23T10:00:00Z"
            }),
        );
        write(
            "mcp-bridge-2.json",
            serde_json::json!({
                "version": MCP_BRIDGE_VERSION,
                "url": "http://127.0.0.1:41002/mcp",
                "token": "bbbb",
                "pid": 2,
                "started_at": "2026-11-23T11:00:00Z"
            }),
        );
        write(
            "mcp-bridge-3.json",
            serde_json::json!({
                "version": 99,
                "url": "http://127.0.0.1:41003/mcp",
                "token": "cccc",
                "pid": 3
            }),
        );
        write(
            "mcp-bridge-4.json",
            serde_json::json!({
                "version": MCP_BRIDGE_VERSION,
                "url": "http://10.0.0.5:41004/mcp",
                "token": "dddd",
                "pid": 4
            }),
        );
        std::fs::write(dir.path().join("mcp-bridge-5.json"), "not json").unwrap();
        std::fs::write(dir.path().join("unrelated.json"), "{}").unwrap();

        let endpoints = read_plugin_bridge_endpoints_in(dir.path().to_str().unwrap());
        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0].pid, 2, "newest started_at first");
        assert_eq!(endpoints[1].pid, 1);
        assert_eq!(
            mcp_bridge_path(dir.path().to_str().unwrap(), 7),
            dir.path().join("mcp-bridge-7.json").display().to_string()
        );
    }

    #[test]
    fn daemon_endpoint_round_trips_and_rejects_foreign_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DAEMON_DISCOVERY_FILE);
        let endpoint = DaemonEndpoint {
            version: DAEMON_DISCOVERY_VERSION,
            url: "http://127.0.0.1:3033/mcp".into(),
            pid: 42,
            runtime_mode: "personal".into(),
            started_at: String::new(),
        };
        std::fs::write(&path, serde_json::to_string(&endpoint).unwrap()).unwrap();
        assert_eq!(read_daemon_endpoint_from(&path), Some(endpoint.clone()));

        let foreign = DaemonEndpoint {
            url: "http://10.0.0.5:3033/mcp".into(),
            ..endpoint
        };
        std::fs::write(&path, serde_json::to_string(&foreign).unwrap()).unwrap();
        assert!(read_daemon_endpoint_from(&path).is_none());
    }

    #[test]
    fn listen_addr_and_public_url() {
        let personal = Config {
            port: 3030,
            runtime_mode: "personal".into(),
            ..Default::default()
        };
        assert_eq!(personal.listen_addr(), "127.0.0.1:3030");
        let server = Config {
            port: 3030,
            runtime_mode: "server".into(),
            ..Default::default()
        };
        assert_eq!(server.listen_addr(), "0.0.0.0:3030");
        let custom = Config {
            port: 9,
            runtime_mode: "personal".into(),
            bind_address: "10.0.0.5".into(),
            ..Default::default()
        };
        assert_eq!(custom.listen_addr(), "10.0.0.5:9");
        assert_eq!(personal.public_base_url(), "http://127.0.0.1:3030");
    }

    #[test]
    fn default_listen_addr_is_bare_port() {
        let cfg = Config {
            port: 3030,
            ..Default::default()
        };
        assert_eq!(cfg.listen_addr(), ":3030");
    }

    #[test]
    fn memory_git_store_personal_claims_json() {
        let cfg: Config =
            serde_json::from_str(r#"{"memory": {"projection_enabled": true, "git_store": {"personal_claims": "in_repo"}}}"#)
                .unwrap();
        assert!(cfg.memory.projection_enabled);
        assert_eq!(cfg.memory.git_store.personal_claims, "in_repo");
    }

    /// C7: `memory.schema_enforcement` defaults to `warn` and accepts the
    /// `strict` opt-in.
    #[test]
    fn memory_schema_enforcement_config() {
        let cfg: Config =
            serde_json::from_str(r#"{"memory": {"schema_enforcement": "strict"}}"#).unwrap();
        assert_eq!(cfg.memory.schema_enforcement, "strict");
        assert_eq!(default_config().memory.schema_enforcement, "warn");
        let empty: Config = serde_json::from_str(r#"{"memory": {}}"#).unwrap();
        assert_eq!(empty.memory.schema_enforcement, "warn");
    }

    #[test]
    fn personal_claims_env_level_normalization() {
        assert_eq!(
            normalize_personal_claims_level("DB_ONLY").as_deref(),
            Some("db_only")
        );
        assert_eq!(
            normalize_personal_claims_level(" stub ").as_deref(),
            Some("stub")
        );
        assert_eq!(
            normalize_personal_claims_level("in_repo").as_deref(),
            Some("in_repo")
        );
        assert_eq!(normalize_personal_claims_level("bogus"), None);
        assert_eq!(normalize_personal_claims_level(""), None);
    }

    #[test]
    fn projection_explicitly_set_reads_only_the_file_key() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, r#"{"port": 4040}"#).unwrap();
        assert_eq!(projection_explicitly_set(path.to_str().unwrap()), None);
        std::fs::write(&path, r#"{"memory": {"projection_enabled": false}}"#).unwrap();
        assert_eq!(
            projection_explicitly_set(path.to_str().unwrap()),
            Some(false)
        );
        assert_eq!(projection_explicitly_set(""), None);
    }

    #[test]
    fn world_state_code_cache_disabled() {
        let cfg: Config =
            serde_json::from_str(r#"{"world_state": {"code_cache_disabled": true}}"#).unwrap();
        assert!(cfg.world_state.code_cache_disabled);
        assert!(!default_config().world_state.code_cache_disabled);
    }

    #[test]
    fn search_fusion_config() {
        let cfg: Config = serde_json::from_str(r#"{"search": {"fusion": "rrf"}}"#).unwrap();
        assert_eq!(cfg.search.fusion, "rrf");
        assert_eq!(default_config().search.fusion, "additive");
        let empty: Config = serde_json::from_str(r#"{"search": {}}"#).unwrap();
        assert_eq!(empty.search.fusion, "additive");
    }

    /// A4: `search.query_expansion` defaults to `symbol_variant` and accepts
    /// the `off` escape hatch.
    #[test]
    fn search_query_expansion_config() {
        let cfg: Config =
            serde_json::from_str(r#"{"search": {"query_expansion": "off"}}"#).unwrap();
        assert_eq!(cfg.search.query_expansion, "off");
        assert_eq!(default_config().search.query_expansion, "symbol_variant");
        let empty: Config = serde_json::from_str(r#"{"search": {}}"#).unwrap();
        assert_eq!(empty.search.query_expansion, "symbol_variant");
    }

    /// A3: `search.rerank` defaults to `off` (activation guided by the A1
    /// eval numbers) and accepts `local`.
    #[test]
    fn search_rerank_config() {
        let cfg: Config = serde_json::from_str(r#"{"search": {"rerank": "local"}}"#).unwrap();
        assert_eq!(cfg.search.rerank, "local");
        assert_eq!(default_config().search.rerank, "off");
        let empty: Config = serde_json::from_str(r#"{"search": {}}"#).unwrap();
        assert_eq!(empty.search.rerank, "off");
    }

    /// E14: `search.agentic.*` defaults (max_steps 5, token_budget 120000,
    /// max_repeated_searches 2, completion_check warn, min coverage 0.60)
    /// and the retrocompatible missing-block path.
    #[test]
    fn agentic_config_defaults() {
        let cfg = default_config();
        assert_eq!(cfg.search.agentic.max_steps, 5);
        assert_eq!(cfg.search.agentic.token_budget, 120_000);
        assert_eq!(cfg.search.agentic.max_repeated_searches, 2);
        assert_eq!(cfg.search.agentic.completion_check, "warn");
        assert!((cfg.search.agentic.completion_min_coverage - 0.60).abs() < f64::EPSILON);

        let empty: Config = serde_json::from_str(r#"{"search": {}}"#).unwrap();
        assert_eq!(empty.search.agentic, AgenticConfig::default());
    }

    /// E14: full JSON override of every `search.agentic` key.
    #[test]
    fn agentic_config_overrides() {
        let cfg: Config = serde_json::from_str(
            r#"{"search": {"agentic": {
                "max_steps": 7,
                "token_budget": 40000,
                "max_repeated_searches": 4,
                "completion_check": "enforce",
                "completion_min_coverage": 0.75
            }}}"#,
        )
        .unwrap();
        assert_eq!(cfg.search.agentic.max_steps, 7);
        assert_eq!(cfg.search.agentic.token_budget, 40_000);
        assert_eq!(cfg.search.agentic.max_repeated_searches, 4);
        assert_eq!(cfg.search.agentic.completion_check, "enforce");
        assert!((cfg.search.agentic.completion_min_coverage - 0.75).abs() < f64::EPSILON);
    }

    /// E14: a partial block keeps the missing keys at their defaults; an
    /// unknown `completion_check` value parses as-is (the resolution and the
    /// warn are `AgenticSettings::from_config`'s job, not the parse).
    #[test]
    fn agentic_config_missing_block_uses_defaults() {
        let cfg: Config =
            serde_json::from_str(r#"{"search": {"agentic": {"max_steps": 3}}}"#).unwrap();
        assert_eq!(cfg.search.agentic.max_steps, 3);
        assert_eq!(cfg.search.agentic.token_budget, 120_000);
        assert_eq!(cfg.search.agentic.completion_check, "warn");

        let cfg: Config =
            serde_json::from_str(r#"{"search": {"agentic": {"completion_check": "bogus"}}}"#)
                .unwrap();
        assert_eq!(cfg.search.agentic.completion_check, "bogus");
    }

    /// `tasks.*` (E16): durable task store defaults and file overlay.
    #[test]
    fn tasks_config_defaults() {
        let dflt = default_config();
        assert_eq!(dflt.tasks.lease_secs, 30);
        assert_eq!(dflt.tasks.heartbeat_secs, 10);
        assert_eq!(dflt.tasks.max_recoveries, 3);
        assert_eq!(dflt.tasks.retention_days, 30);

        let cfg: Config =
            serde_json::from_str(r#"{"tasks": {"lease_secs": 45, "max_recoveries": 5}}"#).unwrap();
        assert_eq!(cfg.tasks.lease_secs, 45);
        assert_eq!(cfg.tasks.heartbeat_secs, 10);
        assert_eq!(cfg.tasks.max_recoveries, 5);
        assert_eq!(cfg.tasks.retention_days, 30);
    }

    /// `telemetry.*` (F17): OTLP export is off by default; the file overlays
    /// individual keys and keeps the remaining defaults.
    #[test]
    fn telemetry_config_defaults() {
        let dflt = default_config();
        assert!(!dflt.telemetry.otlp.enabled);
        assert_eq!(dflt.telemetry.otlp.endpoint, "http://127.0.0.1:4318");
        assert_eq!(dflt.telemetry.otlp.protocol, "http/protobuf");
        assert_eq!(dflt.telemetry.otlp.service_name, "ibis");
        assert!((dflt.telemetry.otlp.sample_ratio - 0.1).abs() < f64::EPSILON);
        assert!(dflt.telemetry.otlp.headers.is_empty());

        let cfg: Config = serde_json::from_str(
            r#"{"telemetry":{"otlp":{"enabled":true,"sample_ratio":1.0,"headers":{"x-api-key":"secret"}}}}"#,
        )
        .unwrap();
        assert!(cfg.telemetry.otlp.enabled);
        assert_eq!(cfg.telemetry.otlp.sample_ratio, 1.0);
        assert_eq!(cfg.telemetry.otlp.protocol, "http/protobuf");
        assert_eq!(
            cfg.telemetry
                .otlp
                .headers
                .get("x-api-key")
                .map(String::as_str),
            Some("secret")
        );
    }

    /// `harness.*` (G20): default = current behavior; profiles overlay with
    /// `match`, sampling and hidden groups.
    #[test]
    fn harness_config_defaults() {
        let dflt = default_config();
        assert!(dflt.harness.profiles.is_empty());
        assert_eq!(dflt.harness.default.sampling, "auto");
        assert!(dflt.harness.default.hidden_tool_groups.is_empty());

        let cfg: Config = serde_json::from_str(
            r#"{"harness":{"default":{"sampling":"never"},"profiles":[
                {"match":["cursor"],"name":"cursor","sampling":"never","hidden_tool_groups":["settings"]}
            ]}}"#,
        )
        .unwrap();
        assert_eq!(cfg.harness.default.sampling, "never");
        assert_eq!(cfg.harness.profiles.len(), 1);
        assert_eq!(cfg.harness.profiles[0].match_names, vec!["cursor"]);
        assert_eq!(cfg.harness.profiles[0].hidden_tool_groups, vec!["settings"]);

        // `settings_apply` serializes the whole Config: the `match` rename and
        // the profiles must survive a round-trip.
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"match\""), "match rename lost: {json}");
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.harness, cfg.harness);
    }

    /// `ai.consolidation` (F4 §B.5): on by default since WQ-12 T0.1, the file
    /// overlays the knob, and a partial `ai` object keeps the default interval.
    #[test]
    fn ai_consolidation_config() {
        let dflt = default_config();
        assert!(dflt.ai.consolidation.enabled, "WQ-12 T0.1 default");
        assert_eq!(dflt.ai.consolidation.interval_secs, 3600);
        // C9: the duplicate-lookup similarity floor ships at 0.80.
        assert!((dflt.ai.consolidation.dup_similarity_min - 0.80).abs() < f64::EPSILON);
        // F6: the explicit tool/automation safe bar ships at 0.90.
        assert!((dflt.ai.consolidation.safe_merge_similarity - 0.90).abs() < f64::EPSILON);

        let cfg: Config = serde_json::from_str(
            r#"{"ai": {"consolidation": {"enabled": false, "interval_secs": 600}}}"#,
        )
        .unwrap();
        assert!(!cfg.ai.consolidation.enabled);
        assert_eq!(cfg.ai.consolidation.interval_secs, 600);
        assert!((cfg.ai.consolidation.dup_similarity_min - 0.80).abs() < f64::EPSILON);
        assert!((cfg.ai.consolidation.safe_merge_similarity - 0.90).abs() < f64::EPSILON);

        // The C9/F6 knobs overlay like the rest of the consolidation object.
        let cfg: Config = serde_json::from_str(
            r#"{"ai": {"consolidation": {"dup_similarity_min": 0.9, "safe_merge_similarity": 0.85}}}"#,
        )
        .unwrap();
        assert!((cfg.ai.consolidation.dup_similarity_min - 0.9).abs() < f64::EPSILON);
        assert!((cfg.ai.consolidation.safe_merge_similarity - 0.85).abs() < f64::EPSILON);

        // Missing consolidation key under a present `ai` → defaults apply.
        let cfg: Config =
            serde_json::from_str(r#"{"ai": {"reasoning": {"provider": "ollama"}}}"#).unwrap();
        assert!(cfg.ai.consolidation.enabled);
        assert_eq!(cfg.ai.consolidation.interval_secs, 3600);
        assert!((cfg.ai.consolidation.dup_similarity_min - 0.80).abs() < f64::EPSILON);
        assert!((cfg.ai.consolidation.safe_merge_similarity - 0.90).abs() < f64::EPSILON);
    }

    /// `ai.decide.shadow` (D11): shadow mode ships on and overlays like the
    /// rest of the `ai` object.
    #[test]
    fn ai_decide_shadow_config() {
        let dflt = default_config();
        assert!(dflt.ai.decide.shadow);

        let cfg: Config = serde_json::from_str(r#"{"ai": {"decide": {"shadow": false}}}"#).unwrap();
        assert!(!cfg.ai.decide.shadow);

        // Missing decide key under a present `ai` → shadow stays on.
        let cfg: Config =
            serde_json::from_str(r#"{"ai": {"consolidation": {"enabled": true}}}"#).unwrap();
        assert!(cfg.ai.decide.shadow);
    }

    /// WQ-13 B6.2/C5: `identity.continuation.resolve` defaults to `task`,
    /// overlays like the rest of the config, and an unknown value warns and
    /// falls back to `task`. `auto` is a known, opt-in C5 value (never a
    /// default).
    #[test]
    fn identity_continuation_resolve_config() {
        use crate::config::ContinuationResolve;

        let dflt = default_config();
        assert_eq!(dflt.identity.continuation.resolve, "task");
        assert_eq!(
            dflt.identity.continuation.resolve_policy(),
            (ContinuationResolve::Task, Vec::new())
        );

        let cfg: Config =
            serde_json::from_str(r#"{"identity": {"continuation": {"resolve": "declaration"}}}"#)
                .unwrap();
        assert_eq!(
            cfg.identity.continuation.resolve_policy(),
            (ContinuationResolve::Declaration, Vec::new())
        );

        // C5: `auto` is a known value and parses trimmed/case-insensitively.
        let cfg: Config =
            serde_json::from_str(r#"{"identity": {"continuation": {"resolve": " Auto "}}}"#)
                .unwrap();
        assert_eq!(
            cfg.identity.continuation.resolve_policy(),
            (ContinuationResolve::Auto, Vec::new())
        );

        // Case/whitespace tolerant, like the other knob parsers.
        let cfg: Config =
            serde_json::from_str(r#"{"identity": {"continuation": {"resolve": "  TASK "}}}"#)
                .unwrap();
        assert_eq!(
            cfg.identity.continuation.resolve_policy(),
            (ContinuationResolve::Task, Vec::new())
        );

        // Missing keys keep the default.
        let cfg: Config = serde_json::from_str(r#"{"identity": {}}"#).unwrap();
        assert_eq!(cfg.identity.continuation.resolve, "task");
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.identity.continuation.resolve, "task");

        // Unknown values warn and use `task`; `auto` is no longer unknown.
        for value in ["reason", ""] {
            let (policy, warnings) = IdentityContinuationConfig {
                resolve: value.to_string(),
            }
            .resolve_policy();
            assert_eq!(policy, ContinuationResolve::Task);
            if value.is_empty() {
                assert!(warnings.is_empty(), "empty is the default, no warning");
            } else {
                assert_eq!(warnings.len(), 1);
                assert!(
                    warnings[0].contains("identity.continuation.resolve"),
                    "{}",
                    warnings[0]
                );
                assert!(warnings[0].contains("using \"task\""), "{}", warnings[0]);
            }
        }

        assert_eq!(ContinuationResolve::ALL.len(), 3);
        assert_eq!(ContinuationResolve::Task.as_str(), "task");
        assert_eq!(ContinuationResolve::Declaration.as_str(), "declaration");
        assert_eq!(ContinuationResolve::Auto.as_str(), "auto");
    }

    /// `ai.response_cache` (D12): opt-in, 7-day TTL, overlays like the rest
    /// of the `ai` object.
    #[test]
    fn ai_response_cache_config() {
        let dflt = default_config();
        assert!(!dflt.ai.response_cache.enabled);
        assert_eq!(dflt.ai.response_cache.ttl_secs, 7 * 24 * 60 * 60);

        let cfg: Config = serde_json::from_str(
            r#"{"ai": {"response_cache": {"enabled": true, "ttl_secs": 3600}}}"#,
        )
        .unwrap();
        assert!(cfg.ai.response_cache.enabled);
        assert_eq!(cfg.ai.response_cache.ttl_secs, 3600);

        // Partial object: the missing key keeps its default.
        let cfg: Config =
            serde_json::from_str(r#"{"ai": {"response_cache": {"enabled": true}}}"#).unwrap();
        assert!(cfg.ai.response_cache.enabled);
        assert_eq!(cfg.ai.response_cache.ttl_secs, 7 * 24 * 60 * 60);

        // Missing section under a present `ai` → cache stays off.
        let cfg: Config = serde_json::from_str(r#"{"ai": {"decide": {"shadow": false}}}"#).unwrap();
        assert!(!cfg.ai.response_cache.enabled);
    }

    /// C8: `ai.observations` is on by default since WQ-12 T0.1 and overlays
    /// like the rest of the `ai` object.
    #[test]
    fn ai_observations_config() {
        let dflt = default_config();
        assert!(dflt.ai.observations.enabled, "WQ-12 T0.1 default");
        assert_eq!(dflt.ai.observations.min_cluster_size, 2);
        assert_eq!(dflt.ai.observations.max_members, 12);
        assert_eq!(dflt.ai.observations.hub_degree_max, 10);
        assert_eq!(dflt.ai.observations.max_clusters_per_repo, 25);
        assert_eq!(dflt.ai.observations.max_members_examined, 500);
        assert_eq!(dflt.ai.observations.max_scopes_per_project, 8);
        assert_eq!(dflt.ai.observations.max_llm_summaries_per_pass, 10);
        assert_eq!(
            dflt.ai.observations.families,
            vec![
                "fix_root_cause".to_string(),
                "issue".to_string(),
                "symbol".to_string(),
                "file".to_string()
            ]
        );
        assert!(!dflt.ai.observations.decide_shadow);

        let cfg: Config = serde_json::from_str(
            r#"{"ai": {"observations": {
                "enabled": true,
                "max_llm_summaries_per_pass": 3,
                "families": ["file", "bogus"]
            }}}"#,
        )
        .unwrap();
        assert!(cfg.ai.observations.enabled);
        assert_eq!(cfg.ai.observations.max_llm_summaries_per_pass, 3);
        assert_eq!(
            cfg.ai.observations.families,
            vec!["file".to_string(), "bogus".to_string()],
            "resolution (and the warn) happens in ibis-search"
        );
        // Partial object keeps the other defaults.
        assert_eq!(cfg.ai.observations.max_members, 12);

        // Explicit opt-out still works.
        let cfg: Config =
            serde_json::from_str(r#"{"ai": {"observations": {"enabled": false}}}"#).unwrap();
        assert!(!cfg.ai.observations.enabled);

        // Missing section under a present `ai` → default stays on.
        let cfg: Config = serde_json::from_str(r#"{"ai": {"decide": {"shadow": false}}}"#).unwrap();
        assert!(cfg.ai.observations.enabled);
    }

    #[test]
    fn unknown_keys_ignored_and_defaults_kept() {
        // Overlay semantics: unknown keys ignored, missing keys keep defaults.
        let cfg: Config = serde_json::from_str(r#"{"nope": 1, "port": 4040}"#).unwrap();
        assert_eq!(cfg.port, 4040);
        assert_eq!(cfg.db_namespace, "ibis");
        assert_eq!(cfg.gemini_default_rpm, 100);
    }

    #[test]
    fn gemini_clouds_nesting_is_object_with_keys() {
        // ai.reasoning.clouds.gemini is an OBJECT containing keys — not a bare array.
        let cfg: Config = serde_json::from_str(
            r#"{"ai": {"reasoning": {"clouds": {"gemini": {"keys": [{"key": "k", "rpm": 15}]}}}}}"#,
        )
        .unwrap();
        assert_eq!(cfg.ai.reasoning.clouds.gemini.keys.len(), 1);
        assert_eq!(cfg.ai.reasoning.clouds.gemini.keys[0].rpm, 15);
    }

    #[test]
    fn resolve_path_table() {
        let base_dir = "C:\\app\\bin";
        let cases = vec![
            (
                "Absolute Path remains same",
                "D:\\data\\file.db",
                "D:\\data\\file.db",
            ),
            ("Empty Path remains empty", "", ""),
            ("Unix absolute path", "/var/log/file.db", "/var/log/file.db"),
            (
                "Windows mixed slash absolute path",
                "E:/data\\file.db",
                "E:/data\\file.db",
            ),
        ];
        for (name, path, expected) in cases {
            let got = resolve_path(base_dir, path);
            assert_eq!(got, expected, "case {name}");
        }
        let rel = resolve_path(base_dir, "data/file.db");
        // The base is a Windows-style path; the host MAIN_SEPARATOR decides the
        // join output ("\" on Windows, "/" elsewhere).
        let expected = if cfg!(windows) {
            "C:\\app\\bin\\data\\file.db"
        } else {
            "C:\\app\\bin/data/file.db"
        };
        assert_eq!(rel, expected);
        let dot = resolve_path(base_dir, ".");
        assert_eq!(dot, base_dir);
    }

    #[test]
    fn normalize_and_live_runtime() {
        assert_eq!(normalize_runtime_mode(" Personal "), "personal");
        assert!(is_live_runtime("plugin"));
        assert!(is_live_runtime("PERSONAL"));
        assert!(!is_live_runtime("server"));
        assert!(!is_live_runtime(""));
        assert!(is_plugin_runtime("PLUGIN"));
    }

    #[test]
    fn git_token_matching() {
        let cfg = Config {
            git_tokens: HashMap::from([
                ("github.com".to_string(), "gh".to_string()),
                ("default".to_string(), "def".to_string()),
            ]),
            ..Default::default()
        };
        assert_eq!(cfg.get_git_token("https://github.com/x/y"), "gh");
        assert_eq!(cfg.get_git_token("https://gitlab.com/x/y"), "def");
        let star = Config {
            git_tokens: HashMap::from([("*".to_string(), "any".to_string())]),
            ..Default::default()
        };
        assert_eq!(star.get_git_token("https://gitlab.com/x"), "any");
    }

    // ── WQ-8: endpoint registry schema and pure validation ───────────────

    fn error_code(result: Result<(), ConfigValidationError>) -> Option<ValidationCode> {
        result.err().map(|error| error.code)
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn valid_endpoint() -> EndpointConfig {
        EndpointConfig {
            kind: "openai_chat".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: Redacted::new("sk-test".into()),
            models: EndpointModels {
                chat: "model-a".into(),
                embed: String::new(),
            },
            ..Default::default()
        }
    }

    /// Serde contract: snake_case kind/auth/cost/origin strings, defaults
    /// materialize, `dimensions` round-trips and secrets stay transparent.
    #[test]
    fn endpoint_config_serde_round_trip() {
        let json = r#"{
            "kind": "openai_chat",
            "base_url": "https://api.example.com/v1",
            "api_key": "sk-secret",
            "api_key_env": "EXAMPLE_API_KEY",
            "auth": "header",
            "auth_name": "x-api-key",
            "headers": {"x-org": "acme", "x-token": "header-secret"},
            "models": {"chat": "model-a", "embed": "embed-a"},
            "dimensions": 1024,
            "cost": "free",
            "origin": "local",
            "usd_per_mtok_in": 0.5,
            "usd_per_mtok_out": 1.5,
            "backend": "opencode",
            "keys": [{"key": "g-key", "rpm": 15}]
        }"#;
        let endpoint: EndpointConfig = serde_json::from_str(json).unwrap();
        assert_eq!(endpoint.kind, "openai_chat");
        assert_eq!(endpoint.base_url, "https://api.example.com/v1");
        assert_eq!(endpoint.api_key.get(), "sk-secret");
        assert_eq!(endpoint.api_key_env, "EXAMPLE_API_KEY");
        assert_eq!(endpoint.auth, "header");
        assert_eq!(endpoint.auth_name, "x-api-key");
        assert_eq!(
            endpoint
                .headers
                .get("x-org")
                .map(|value| value.get().as_str()),
            Some("acme")
        );
        assert_eq!(endpoint.models.chat, "model-a");
        assert_eq!(endpoint.models.embed, "embed-a");
        assert_eq!(endpoint.dimensions, Some(1024));
        assert_eq!(endpoint.cost, "free");
        assert_eq!(endpoint.origin, "local");
        assert_eq!(endpoint.usd_per_mtok_in, Some(0.5));
        assert_eq!(endpoint.usd_per_mtok_out, Some(1.5));
        assert_eq!(endpoint.backend, "opencode");
        assert_eq!(endpoint.keys[0].rpm, 15);

        let value = serde_json::to_value(&endpoint).unwrap();
        assert_eq!(value["kind"], "openai_chat");
        assert_eq!(value["auth"], "header");
        assert_eq!(value["cost"], "free");
        assert_eq!(value["origin"], "local");
        assert_eq!(value["dimensions"], 1024);
        assert_eq!(value["api_key"], "sk-secret");
        assert_eq!(value["headers"]["x-token"], "header-secret");
        assert_eq!(value["models"]["chat"], "model-a");
        assert_eq!(value["keys"][0]["key"], "g-key");

        let back: EndpointConfig = serde_json::from_value(value).unwrap();
        assert_eq!(back, endpoint);
    }

    /// Defaults materialize from an empty object; empty registries are omitted
    /// from the config JSON while `ai.embedding.dimensions` is always written.
    #[test]
    fn endpoint_config_defaults_and_empty_maps() {
        let endpoint: EndpointConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(endpoint, EndpointConfig::default());
        assert_eq!(endpoint.dimensions, None);
        assert_eq!(
            endpoint.effective_dimensions(),
            DEFAULT_EMBEDDING_DIMENSIONS
        );
        assert!(endpoint.models.chat.is_empty());
        assert!(endpoint.headers.is_empty());
        assert!(endpoint.keys.is_empty());

        let cfg = default_config();
        let value = serde_json::to_value(&cfg).unwrap();
        assert!(value["ai"].get("endpoints").is_none());
        assert!(value["ai"].get("agent_backends").is_none());
        assert_eq!(value["ai"]["embedding"]["dimensions"], 768);
        assert!(value["ai"]["embedding"].get("endpoint").is_none());

        let back: Config = serde_json::from_value(value).unwrap();
        assert_eq!(back, cfg);
    }

    /// Contracts §2.6 tables: kinds, capabilities and defaults.
    #[test]
    fn endpoint_kind_auth_cost_origin_tables() {
        for kind in EndpointKind::ALL {
            assert_eq!(EndpointKind::parse(kind.as_str()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(EndpointKind::parse("bogus"), None);
        assert_eq!(EndpointKind::parse(""), None);

        assert_eq!(
            EndpointKind::OpenAiChat.default_auth(),
            EndpointAuth::Bearer
        );
        assert_eq!(
            EndpointKind::OpenAiEmbed.default_auth(),
            EndpointAuth::Bearer
        );
        assert_eq!(
            EndpointKind::AnthropicMessages.default_auth(),
            EndpointAuth::Header
        );
        assert_eq!(EndpointKind::Gemini.default_auth(), EndpointAuth::Query);
        assert_eq!(EndpointKind::Ollama.default_auth(), EndpointAuth::None);
        assert_eq!(EndpointKind::ClaudeCode.default_auth(), EndpointAuth::None);
        assert_eq!(EndpointAuth::Header.default_name(), Some("x-api-key"));
        assert_eq!(EndpointAuth::Query.default_name(), Some("key"));
        assert_eq!(EndpointAuth::Bearer.default_name(), None);
        assert_eq!(EndpointAuth::None.default_name(), None);

        assert!(EndpointKind::OpenAiChat.is_http());
        assert!(!EndpointKind::OpenAiChat.is_agent());
        assert!(EndpointKind::Pi.is_agent());
        assert!(EndpointKind::Gemini.supports_embed());
        assert!(EndpointKind::Ollama.supports_embed());
        assert!(!EndpointKind::OpenAiChat.supports_embed());
        assert!(EndpointKind::OpenAiChat.supports_chat());
        assert!(!EndpointKind::OpenAiEmbed.supports_chat());
        assert_eq!(EndpointKind::ClaudeCode.agent_backend_key(), Some("claude"));
        assert_eq!(EndpointKind::Ollama.agent_backend_key(), None);

        for auth in [
            EndpointAuth::None,
            EndpointAuth::Bearer,
            EndpointAuth::Header,
            EndpointAuth::Query,
        ] {
            assert_eq!(EndpointAuth::parse(auth.as_str()), Some(auth));
        }
        assert_eq!(EndpointAuth::parse("basic"), None);

        for cost in [
            EndpointCost::Free,
            EndpointCost::Subscription,
            EndpointCost::Paid,
        ] {
            assert_eq!(EndpointCost::parse(cost.as_str()), Some(cost));
        }
        assert_eq!(EndpointCost::default(), EndpointCost::Paid);

        for origin in [EndpointOrigin::Local, EndpointOrigin::Cloud] {
            assert_eq!(EndpointOrigin::parse(origin.as_str()), Some(origin));
        }
        assert_eq!(
            EndpointOrigin::for_base_url("http://127.0.0.1:8081/v1"),
            EndpointOrigin::Local
        );
        assert_eq!(
            EndpointOrigin::for_base_url("http://localhost:8081/v1"),
            EndpointOrigin::Local
        );
        assert_eq!(
            EndpointOrigin::for_base_url("https://api.example.com/v1"),
            EndpointOrigin::Cloud
        );

        for permission in [
            AgentPermission::DenyAll,
            AgentPermission::ReadOnly,
            AgentPermission::Ask,
            AgentPermission::Allow,
        ] {
            assert_eq!(
                AgentPermission::parse(permission.as_str()),
                Some(permission)
            );
        }
        assert_eq!(AgentPermission::parse("bogus"), None);

        assert!(is_builtin_agent_backend("opencode"));
        assert!(!is_builtin_agent_backend("Opencode"));
        assert!(!is_builtin_agent_backend("custom"));
        assert_eq!(legacy_endpoint_kind("gemini"), Some(EndpointKind::Gemini));
        assert_eq!(
            legacy_endpoint_kind("openai_compat"),
            Some(EndpointKind::OpenAiChat)
        );
        assert_eq!(
            legacy_endpoint_kind("claude"),
            Some(EndpointKind::AnthropicMessages)
        );
        assert_eq!(legacy_endpoint_kind("other"), None);
        assert_eq!(
            legacy_endpoint_name(EndpointKind::AnthropicMessages),
            Some("claude")
        );
        assert_eq!(legacy_endpoint_name(EndpointKind::Ollama), None);
    }

    /// Effective defaults and the file > environment credential order.
    #[test]
    fn endpoint_effective_defaults_and_credential_resolution() {
        let local = EndpointConfig {
            kind: "openai_chat".into(),
            base_url: "http://127.0.0.1:8081/v1".into(),
            ..Default::default()
        };
        assert_eq!(local.effective_auth(), EndpointAuth::Bearer);
        assert_eq!(local.effective_auth_name(), None);
        assert_eq!(local.effective_cost(), EndpointCost::Paid);
        assert_eq!(local.effective_origin(), EndpointOrigin::Local);
        assert_eq!(local.effective_dimensions(), 768);
        assert_eq!(local.effective_backend(), "openai_chat");

        // `claude_code` resolves to the built-in `claude` backend key; an
        // explicit backend always wins (contracts §2.2).
        let claude_code = EndpointConfig {
            kind: "claude_code".into(),
            ..Default::default()
        };
        assert_eq!(claude_code.effective_backend(), "claude");
        let explicit_backend = EndpointConfig {
            kind: "claude_code".into(),
            backend: "custom".into(),
            ..Default::default()
        };
        assert_eq!(explicit_backend.effective_backend(), "custom");

        let anthropic = EndpointConfig {
            kind: "anthropic_messages".into(),
            ..Default::default()
        };
        assert_eq!(anthropic.effective_auth(), EndpointAuth::Header);
        assert_eq!(anthropic.effective_auth_name(), Some("x-api-key"));

        let gemini = EndpointConfig {
            kind: "gemini".into(),
            ..Default::default()
        };
        assert_eq!(gemini.effective_auth(), EndpointAuth::Query);
        assert_eq!(gemini.effective_auth_name(), Some("key"));

        let mut endpoint = EndpointConfig {
            api_key: Redacted::new("file-key".into()),
            api_key_env: "TEST_API_KEY".into(),
            ..Default::default()
        };
        let env = |name: &str| (name == "TEST_API_KEY").then_some("env-key".to_string());
        assert_eq!(
            endpoint.resolve_api_key(&env).as_deref(),
            Some("file-key"),
            "file value wins over the environment"
        );
        endpoint.api_key = Redacted::new(String::new());
        assert_eq!(endpoint.resolve_api_key(&env).as_deref(), Some("env-key"));
        assert!(endpoint.has_credential(&env));
        assert_eq!(endpoint.resolve_api_key(&no_env), None);
        assert!(!endpoint.has_credential(&no_env));
        endpoint.api_key_env = String::new();
        assert_eq!(endpoint.resolve_api_key(&env), None);
        endpoint.auth = "none".into();
        assert!(endpoint.has_credential(&no_env));

        let gemini_with_keys = EndpointConfig {
            kind: "gemini".into(),
            keys: vec![GeminiKeyConfig {
                key: "k".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(gemini_with_keys.has_credential(&no_env));
    }

    /// Contracts §2.5 defaults: the `claude` row plus the per-key overrides.
    #[test]
    fn agent_backend_defaults_and_per_key() {
        let default = AgentBackendConfig::default();
        assert!(!default.enabled);
        assert_eq!(default.binary, "claude");
        assert!(!default.auto_start);
        assert_eq!(default.permissions.reasoning, "deny_all");
        assert_eq!(default.permissions.delegation, "ask");
        assert_eq!(default.limits.max_concurrent_sessions, 2);
        assert_eq!(default.limits.timeout_secs, 180);
        assert!(!default.delegation.enabled);
        assert_eq!(default.delegation.max_turns, 40);
        assert_eq!(default.delegation.timeout_secs, 3600);

        let opencode = AgentBackendConfig::for_key("opencode");
        assert_eq!(opencode.binary, "opencode");
        assert!(opencode.auto_start);
        assert_eq!(opencode.permissions.delegation, "ask");
        let pi = AgentBackendConfig::for_key("pi");
        assert_eq!(pi.binary, "pi");
        assert_eq!(pi.permissions.delegation, "deny_all");
        assert!(!pi.auto_start);
        let codex = AgentBackendConfig::for_key("codex");
        assert_eq!(codex.binary, "codex");
        assert!(!codex.auto_start);
        // The antigravity vendor ships as the PyPI `localharness` wheel; the
        // config default must match `ibis_agents::BackendSettings`.
        let antigravity = AgentBackendConfig::for_key("antigravity");
        assert_eq!(antigravity.binary, "localharness");
        assert!(!antigravity.auto_start);

        let effective = AIConfig::default().effective_agent_backends();
        assert_eq!(effective.len(), AGENT_BACKEND_KEYS.len());
        for key in AGENT_BACKEND_KEYS {
            assert!(effective.contains_key(key), "missing {key}");
        }
    }

    /// A partial `ai.agent_backends` object keeps the per-vendor defaults
    /// instead of the generic `claude` row.
    #[test]
    fn agent_backends_partial_json_uses_per_key_defaults() {
        let cfg: Config = serde_json::from_str(
            r#"{"ai":{"agent_backends":{
                "opencode":{"enabled":true},
                "pi":{},
                "claude":{"binary":"C:\\bin\\claude.exe"}
            }}}"#,
        )
        .unwrap();
        let opencode = &cfg.ai.agent_backends["opencode"];
        assert!(opencode.enabled);
        assert!(opencode.auto_start);
        assert_eq!(opencode.binary, "opencode");
        assert_eq!(opencode.permissions.reasoning, "deny_all");
        assert_eq!(opencode.permissions.delegation, "ask");
        let pi = &cfg.ai.agent_backends["pi"];
        assert_eq!(pi.permissions.delegation, "deny_all");
        let claude = &cfg.ai.agent_backends["claude"];
        assert_eq!(claude.binary, "C:\\bin\\claude.exe");
        assert!(!claude.auto_start);

        let cfg: Config =
            serde_json::from_str(r#"{"ai":{"agent_backends":{"opencode":{"auto_start":false}}}}"#)
                .unwrap();
        assert!(!cfg.ai.agent_backends["opencode"].auto_start);
    }

    /// No secret is ever printed by `Debug`: endpoint keys, header values and
    /// the Gemini key pool are redacted.
    #[test]
    fn endpoint_debug_redacts_secrets() {
        let endpoint = EndpointConfig {
            kind: "openai_chat".into(),
            api_key: Redacted::new("super-secret".into()),
            headers: BTreeMap::from([(
                "authorization".to_string(),
                Redacted::new("Bearer header-secret".into()),
            )]),
            keys: vec![GeminiKeyConfig {
                key: "gemini-secret".into(),
                owner: "owner".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let debug = format!("{endpoint:?}");
        assert!(!debug.contains("super-secret"), "{debug}");
        assert!(!debug.contains("header-secret"), "{debug}");
        assert!(!debug.contains("gemini-secret"), "{debug}");
        assert!(debug.contains("***"), "{debug}");
        assert!(debug.contains("authorization"), "{debug}");

        let cfg = Config {
            ai: AIConfig {
                endpoints: BTreeMap::from([("openai".to_string(), endpoint)]),
                ..AIConfig::default()
            },
            ..Config::default()
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("super-secret"), "{debug}");
        assert!(!debug.contains("gemini-secret"), "{debug}");
    }

    /// WQ-8 W1 residual: the legacy `clouds.openai_compat` and
    /// `clouds.claude` keys are plain `String`s but must not appear in
    /// `Debug` output either.
    #[test]
    fn legacy_cloud_debug_redacts_api_keys() {
        let mut cfg = Config::default();
        cfg.ai.reasoning.clouds.openai_compat.api_key = "oa-secret".into();
        cfg.ai.reasoning.clouds.openai_compat.base_url = "https://oa.example/v1".into();
        cfg.ai.reasoning.clouds.claude.api_key = "cl-secret".into();

        let openai = format!("{:?}", cfg.ai.reasoning.clouds.openai_compat);
        assert!(!openai.contains("oa-secret"), "{openai}");
        assert!(openai.contains("***"), "{openai}");
        assert!(openai.contains("https://oa.example/v1"), "{openai}");

        let claude = format!("{:?}", cfg.ai.reasoning.clouds.claude);
        assert!(!claude.contains("cl-secret"), "{}", claude);
        assert!(claude.contains("***"), "{}", claude);

        let debug = format!("{cfg:?}");
        assert!(!debug.contains("oa-secret"), "{debug}");
        assert!(!debug.contains("cl-secret"), "{debug}");
    }

    /// Contracts §5.1 codes for the documented failure cases.
    #[test]
    fn validation_reports_frozen_codes() {
        let legacy = ReasoningConfig::default();
        let agent_backends = BTreeMap::new();
        let ctx = EndpointValidationContext {
            agent_backends: &agent_backends,
            legacy: &legacy,
        };
        let base = valid_endpoint();
        assert!(validate_endpoint("valid", &base, &ctx, &no_env).is_ok());

        let unknown_kind = EndpointConfig {
            kind: "bogus".into(),
            ..base.clone()
        };
        assert_eq!(
            error_code(validate_endpoint("e", &unknown_kind, &ctx, &no_env)),
            Some(ValidationCode::InvalidKind)
        );

        let missing_model = EndpointConfig {
            models: EndpointModels::default(),
            ..base.clone()
        };
        assert_eq!(
            error_code(validate_endpoint("e", &missing_model, &ctx, &no_env)),
            Some(ValidationCode::MissingModel)
        );

        let missing_credential = EndpointConfig {
            api_key: Redacted::new(String::new()),
            ..base.clone()
        };
        assert_eq!(
            error_code(validate_endpoint("e", &missing_credential, &ctx, &no_env)),
            Some(ValidationCode::MissingCredential)
        );

        // A gemini endpoint without its own keys may rely on the legacy
        // clouds.gemini keys (contracts §2.7).
        let mut legacy_gemini = ReasoningConfig::default();
        legacy_gemini.clouds.gemini.keys = vec![GeminiKeyConfig {
            key: "g".into(),
            ..Default::default()
        }];
        let gemini_ctx = EndpointValidationContext {
            agent_backends: &agent_backends,
            legacy: &legacy_gemini,
        };
        let gemini_no_keys = EndpointConfig {
            kind: "gemini".into(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            models: EndpointModels {
                chat: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(validate_endpoint("gemini", &gemini_no_keys, &gemini_ctx, &no_env).is_ok());
        assert_eq!(
            error_code(validate_endpoint("gemini", &gemini_no_keys, &ctx, &no_env)),
            Some(ValidationCode::MissingCredential)
        );

        let invalid_url = EndpointConfig {
            base_url: "api.example.com".into(),
            ..base.clone()
        };
        assert_eq!(
            error_code(validate_endpoint("e", &invalid_url, &ctx, &no_env)),
            Some(ValidationCode::InvalidUrl)
        );

        assert_eq!(
            error_code(validate_endpoint("bad name", &base, &ctx, &no_env)),
            Some(ValidationCode::InvalidName)
        );

        let invalid_auth = EndpointConfig {
            auth: "basic".into(),
            ..base.clone()
        };
        assert_eq!(
            error_code(validate_endpoint("e", &invalid_auth, &ctx, &no_env)),
            Some(ValidationCode::InvalidAuth)
        );

        let zero_dimension = EndpointConfig {
            dimensions: Some(0),
            ..base.clone()
        };
        assert_eq!(
            error_code(validate_endpoint("e", &zero_dimension, &ctx, &no_env)),
            Some(ValidationCode::InvalidDimension)
        );

        let agent = EndpointConfig {
            kind: "opencode".into(),
            backend: "missing".into(),
            models: EndpointModels {
                chat: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            error_code(validate_endpoint("e", &agent, &ctx, &no_env)),
            Some(ValidationCode::UnknownAgentBackend)
        );

        // Reserved legacy name: rejected for a different kind while the
        // legacy credential exists, accepted for the migrated kind.
        let mut legacy_with_claude = ReasoningConfig::default();
        legacy_with_claude.clouds.claude.api_key = "ck".into();
        let reserved_ctx = EndpointValidationContext {
            agent_backends: &agent_backends,
            legacy: &legacy_with_claude,
        };
        assert_eq!(
            error_code(validate_endpoint("claude", &base, &reserved_ctx, &no_env)),
            Some(ValidationCode::ReservedName)
        );
        let migrated = EndpointConfig {
            kind: "anthropic_messages".into(),
            base_url: "https://api.anthropic.com".into(),
            ..base.clone()
        };
        assert!(validate_endpoint("claude", &migrated, &reserved_ctx, &no_env).is_ok());
    }

    /// Embedding selection: unknown endpoint, missing capability, model and
    /// dimension mismatch.
    #[test]
    fn validation_embedding_selection() {
        let mut ai = AIConfig::default();
        assert!(validate_embedding_selection(&ai).is_ok());

        ai.embedding.dimensions = 0;
        assert_eq!(
            error_code(validate_embedding_selection(&ai)),
            Some(ValidationCode::InvalidDimension)
        );

        ai.embedding.dimensions = 1024;
        ai.embedding.endpoint = "missing".into();
        assert_eq!(
            error_code(validate_embedding_selection(&ai)),
            Some(ValidationCode::UnknownEndpoint)
        );

        ai.endpoints.insert(
            "embed".into(),
            EndpointConfig {
                kind: "openai_embed".into(),
                base_url: "https://api.example.com/v1".into(),
                api_key: Redacted::new("k".into()),
                models: EndpointModels {
                    chat: String::new(),
                    embed: "embed-a".into(),
                },
                dimensions: Some(1024),
                ..Default::default()
            },
        );
        ai.embedding.endpoint = "embed".into();
        assert!(validate_embedding_selection(&ai).is_ok());

        ai.embedding.dimensions = 768;
        assert_eq!(
            error_code(validate_embedding_selection(&ai)),
            Some(ValidationCode::DimensionMismatch)
        );

        ai.embedding.dimensions = 1024;
        ai.embedding.endpoint = "chat".into();
        ai.endpoints.insert("chat".into(), valid_endpoint());
        assert_eq!(
            error_code(validate_embedding_selection(&ai)),
            Some(ValidationCode::InvalidKind)
        );
    }

    /// Fallback order shape and reasoning-provider resolution.
    #[test]
    fn validation_fallback_order_and_provider() {
        assert!(
            validate_fallback_order(&["gemini".to_string(), "openai_compat".to_string()]).is_ok()
        );
        assert_eq!(
            error_code(validate_fallback_order(&[
                "gemini".to_string(),
                "gemini".to_string()
            ])),
            Some(ValidationCode::InvalidFallbackOrder)
        );
        assert_eq!(
            error_code(validate_fallback_order(&[" gemini".to_string()])),
            Some(ValidationCode::InvalidFallbackOrder)
        );
        assert_eq!(
            error_code(validate_fallback_order(&[String::new()])),
            Some(ValidationCode::InvalidFallbackOrder)
        );

        let mut ai = AIConfig::default();
        assert!(validate_reasoning_provider(&ai).is_ok());
        ai.reasoning.provider = "missing".into();
        assert_eq!(
            error_code(validate_reasoning_provider(&ai)),
            Some(ValidationCode::UnknownEndpoint)
        );
        ai.endpoints.insert(
            "missing".into(),
            EndpointConfig {
                kind: "openai_chat".into(),
                ..Default::default()
            },
        );
        assert!(validate_reasoning_provider(&ai).is_ok());

        let unknown =
            unknown_fallback_entries(&["gemini".to_string(), "other".to_string()], &ai.endpoints);
        assert_eq!(unknown, vec!["gemini".to_string(), "other".to_string()]);
    }

    /// Agent backend keys, permission strings and the disabled reference.
    #[test]
    fn validation_agent_backends() {
        let backend = AgentBackendConfig::default();
        assert!(validate_agent_backend("claude", &backend).is_ok());

        let mut empty_permission = AgentBackendConfig::default();
        empty_permission.permissions.reasoning = String::new();
        assert!(
            validate_agent_backend("claude", &empty_permission).is_ok(),
            "empty permission strings mean the default"
        );

        let mut invalid_permission = AgentBackendConfig::default();
        invalid_permission.permissions.delegation = "bogus".into();
        assert_eq!(
            error_code(validate_agent_backend("claude", &invalid_permission)),
            Some(ValidationCode::InvalidPermission)
        );

        assert_eq!(
            error_code(validate_agent_backend("custom", &backend)),
            Some(ValidationCode::UnknownAgentBackend)
        );

        let mut map = BTreeMap::new();
        assert_eq!(
            error_code(validate_agent_backend_reference("claude", &map)),
            Some(ValidationCode::AgentDisabled)
        );
        map.insert(
            "claude".into(),
            AgentBackendConfig {
                enabled: true,
                ..AgentBackendConfig::for_key("claude")
            },
        );
        assert!(validate_agent_backend_reference("claude", &map).is_ok());
        assert_eq!(
            error_code(validate_agent_backend_reference("custom", &map)),
            Some(ValidationCode::UnknownAgentBackend)
        );
    }

    /// The aggregate sweep prefixes fields with their config path.
    #[test]
    fn validate_ai_config_aggregates_with_paths() {
        let mut ai = AIConfig::default();
        ai.endpoints
            .insert("broken".into(), EndpointConfig::default());
        ai.agent_backends
            .insert("custom".into(), AgentBackendConfig::default());
        ai.reasoning.provider = "nope".into();

        let errors = validate_ai_config(&ai, &no_env);
        assert!(
            errors
                .iter()
                .any(|error| error.code == ValidationCode::InvalidKind
                    && error.field == "ai.endpoints.broken.kind"),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.code == ValidationCode::UnknownAgentBackend
                    && error.field == "ai.agent_backends.custom"),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.code == ValidationCode::UnknownEndpoint
                    && error.field == "ai.reasoning.provider"),
            "{errors:?}"
        );
        assert!(validate_ai_config(&AIConfig::default(), &no_env).is_empty());
    }

    /// URL parsing and loopback detection.
    #[test]
    fn http_url_helpers() {
        assert!(is_valid_http_url("http://127.0.0.1:8081/v1"));
        assert!(is_valid_http_url("https://api.example.com"));
        assert!(!is_valid_http_url(""));
        assert!(!is_valid_http_url("api.example.com/v1"));
        assert!(!is_valid_http_url("ftp://api.example.com"));
        assert!(!is_valid_http_url("https:///v1"));
        assert!(!is_valid_http_url("https://api example.com"));

        assert_eq!(http_url_host("http://127.0.0.1:8081/v1"), Some("127.0.0.1"));
        assert_eq!(
            http_url_host("https://user:pass@api.example.com/v1"),
            Some("api.example.com")
        );
        assert_eq!(http_url_host("http://[::1]:8080/v1"), Some("::1"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.1.2.3"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("10.0.0.1"));
        assert!(!is_loopback_host("api.example.com"));
    }

    /// WQ-9 T0.2 + WQ-12 T0.1: the default block is the spec §2.4.2 one with
    /// the master flag on in shadow; every subsystem stays off.
    #[test]
    fn memory_dynamics_defaults_match_the_spec() {
        let d = MemoryDynamicsConfig::default();
        assert!(d.enabled, "WQ-12 T0.1 default");
        assert_eq!(d.mode, "shadow");
        assert!(!d.ingest.enabled);
        assert!(!d.retrieval.enabled);
        assert!(!d.promotion.enabled);
        assert!(!d.decay_sweep.enabled);

        assert_eq!(d.fast_weights.slots, 16);
        assert_eq!(d.fast_weights.tau_attn, 0.15);
        assert_eq!(d.fast_weights.eta_slot, 0.10);
        assert_eq!(d.fast_weights.mu_slot, 0.05);
        assert_eq!(d.fast_weights.alloc_threshold, 0.65);
        assert_eq!(d.fast_weights.gamma_slot, 0.90);

        assert_eq!(d.surprise.semantic_weight, 0.55);
        assert_eq!(d.surprise.structural_weight, 0.30);
        assert_eq!(d.surprise.ticket_weight, 0.15);
        assert_eq!(d.surprise.theta_min, 0.45);
        assert_eq!(d.surprise.theta_max, 0.85);
        assert_eq!(d.surprise.theta_k, 1.5);
        assert_eq!(d.surprise.cold_start_threshold, 0.55);
        assert_eq!(d.surprise.min_members_for_dynamic_threshold, 8);

        assert_eq!(d.momentum.gamma_event, 0.75);
        assert_eq!(d.momentum.beta0, 0.45);
        assert_eq!(d.momentum.tau_fast_secs, 21_600);
        assert_eq!(d.momentum.tau_medium_secs, 259_200);
        assert_eq!(d.momentum.tau_slow_secs, 2_592_000);
        assert_eq!(d.momentum.propagation_depth, 2);
        assert_eq!(d.momentum.propagation_max_nodes, 20);
        assert_eq!(d.momentum.propagation_gamma, 0.5);
        assert_eq!(d.momentum.reflection_momentum_threshold, 0.65);
        assert_eq!(d.momentum.reflection_hard_threshold, 0.75);
        assert_eq!(d.momentum.reflection_extreme_threshold, 0.90);

        assert_eq!(d.top_down.kappa, 0.8);

        assert_eq!(d.synapse.lambda_base, 0.02);
        assert_eq!(d.synapse.lambda_g, 0.002);
        assert_eq!(d.synapse.glial_boost_distinct_session, 0.25);
        assert_eq!(d.synapse.glial_boost_same_session, 0.05);
        assert_eq!(d.synapse.w_min, 0.05);
        assert_eq!(d.synapse.w_max, 2.0);

        assert_eq!(d.decay.default_rate, 0.02);
        assert_eq!(d.decay.access_boost, 0.15);
        assert_eq!(d.decay.structural_changed_factor, 0.25);
        assert_eq!(d.decay.structural_deleted_factor, 0.0);
        assert_eq!(d.decay.structural_unknown_factor, 0.75);
        assert_eq!(d.decay.min_weight, 0.15);
        assert_eq!(d.decay.tier_floor.fast, 0.05);
        assert_eq!(d.decay.tier_floor.medium, 0.20);
        assert_eq!(d.decay.tier_floor.slow, 0.60);

        assert_eq!(d.promotion.min_sessions, 2);
        assert_eq!(d.promotion.min_anchors, 2);
        assert_eq!(d.promotion.min_access_count, 4);
        assert_eq!(d.promotion.min_glial_trace, 0.50);
        assert_eq!(d.promotion.min_confidence, 0.75);
        assert_eq!(d.promotion.residual_surprise_max, 0.35);
        assert_eq!(d.promotion.residual_gamma, 0.8);
        assert_eq!(d.promotion.slow_pass_interval_secs, 604_800);

        assert_eq!(d.buffer.flush_interval_secs, 2);
        assert_eq!(d.buffer.flush_entries, 256);

        assert!(d.access_log.enabled);
        assert_eq!(d.access_log.top_hits, 3);
        assert_eq!(d.access_log.retention_days, 90);

        assert_eq!(d.reflection.cooldown_secs, 600);
        assert_eq!(d.reflection.max_tasks_per_project, 5);

        assert_eq!(d.payload_budget.session_context_max_tokens, 4000);
        assert_eq!(d.payload_budget.memory_search_max_tokens, 2000);
        assert_eq!(d.payload_budget.memory_expand_max_tokens, 4000);
        assert_eq!(d.payload_budget.fixed_sections_max_tokens, 1500);
    }

    /// WQ-9 T4.2 residual 1 back-compat: a pre-T4.2 `payload_budget` block
    /// (without the fixed-section cap) decodes to the 1500-token default.
    #[test]
    fn payload_budget_without_fixed_sections_cap_decodes_to_default() {
        let budget: MemoryDynamicsPayloadBudgetConfig = serde_json::from_str(
            r#"{
                "session_context_max_tokens": 4000,
                "memory_search_max_tokens": 2000,
                "memory_expand_max_tokens": 4000
            }"#,
        )
        .expect("legacy payload budget block");
        assert_eq!(budget.fixed_sections_max_tokens, 1500);

        let dynamics: MemoryDynamicsConfig = serde_json::from_str(
            r#"{
                "enabled": true,
                "mode": "enforce",
                "payload_budget": {"session_context_max_tokens": 3000}
            }"#,
        )
        .expect("legacy dynamics block");
        assert_eq!(dynamics.payload_budget.fixed_sections_max_tokens, 1500);
        assert_eq!(dynamics.payload_budget.memory_search_max_tokens, 2000);

        let explicit: MemoryDynamicsPayloadBudgetConfig =
            serde_json::from_str(r#"{"fixed_sections_max_tokens": 900}"#)
                .expect("explicit fixed cap");
        assert_eq!(explicit.fixed_sections_max_tokens, 900);
        assert_eq!(explicit.session_context_max_tokens, 4000);

        let nested: MemoryDynamicsConfig =
            serde_json::from_str(r#"{"payload_budget": {"fixed_sections_max_tokens": 900}}"#)
                .expect("nested fixed cap");
        assert_eq!(nested.payload_budget.fixed_sections_max_tokens, 900);
    }

    /// Back-compat: a config without the `dynamics` block loads the defaults
    /// (master flag on in shadow, every subsystem off), and an existing
    /// `memory` block keeps working.
    #[test]
    fn memory_dynamics_block_is_optional() {
        let memory: MemoryConfig =
            serde_json::from_str(r#"{"projection_enabled": true}"#).expect("legacy memory block");
        assert!(memory.projection_enabled);
        assert_eq!(memory.dynamics, MemoryDynamicsConfig::default());
        assert!(memory.dynamics.enabled, "WQ-12 T0.1 default");
        assert_eq!(memory.dynamics.mode, "shadow");
        assert!(!memory.dynamics.ingest.enabled);
        assert!(!memory.dynamics.retrieval.enabled);

        let cfg: Config = serde_json::from_str("{}").expect("empty config");
        assert_eq!(cfg.memory.dynamics, MemoryDynamicsConfig::default());
    }

    /// Partial overrides keep the untouched defaults (serde container
    /// `#[serde(default)]` on every dynamics struct).
    #[test]
    fn memory_dynamics_partial_override_keeps_defaults() {
        let d: MemoryDynamicsConfig = serde_json::from_str(
            r#"{
                "enabled": true,
                "mode": "enforce",
                "fast_weights": {"slots": 8},
                "promotion": {"enabled": true, "min_sessions": 3}
            }"#,
        )
        .expect("partial dynamics block");
        assert!(d.enabled);
        assert_eq!(d.mode, "enforce");
        assert_eq!(d.fast_weights.slots, 8);
        assert_eq!(d.fast_weights.tau_attn, 0.15);
        assert!(d.promotion.enabled);
        assert_eq!(d.promotion.min_sessions, 3);
        assert_eq!(d.promotion.min_anchors, 2);
        assert!(!d.retrieval.enabled);
    }

    /// Round-trip: serialize → parse is lossless (settings UI/API use the
    /// same shape).
    #[test]
    fn memory_dynamics_round_trip() {
        let d = MemoryDynamicsConfig::default();
        let json = serde_json::to_string(&d).expect("serialize");
        let back: MemoryDynamicsConfig = serde_json::from_str(&json).expect("parse");
        assert_eq!(back, d);
    }

    /// The shipped `config_master.json` block stays in sync with the code
    /// defaults (and is valid JSON).
    #[test]
    fn config_master_matches_memory_dynamics_defaults() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config_master.json");
        let raw = std::fs::read_to_string(path).expect("config_master.json is readable");
        let cfg: Config = serde_json::from_str(&raw).expect("config_master.json parses");
        assert_eq!(cfg.memory.dynamics, MemoryDynamicsConfig::default());
    }

    /// WQ-14 T0.1: `config_master.json` carries the health defaults, including
    /// the D3 `auto_safe` mode.
    #[test]
    fn config_master_matches_health_defaults() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config_master.json");
        let raw = std::fs::read_to_string(path).expect("config_master.json is readable");
        let cfg: Config = serde_json::from_str(&raw).expect("config_master.json parses");
        assert_eq!(cfg.health, HealthConfig::default());
    }

    /// WQ-14 T0.1: every documented clamp warns and lands on the bound.
    #[test]
    fn health_config_clamps_and_warns() {
        let health = HealthConfig {
            light_secs: 1,
            full_secs: 1,
            rollup_secs: 1,
            retention_days: 1,
            snapshot_retention_days: 0,
            query_timeout_ms: 1,
            max_projects: 0,
            advice: HealthAdviceConfig {
                cooldown_secs: 1,
                max_per_day: 0,
                auto_ingest_max_per_day: 999,
                ..HealthAdviceConfig::default()
            },
            ..HealthConfig::default()
        };
        let (resolved, warnings) = health.resolve();
        assert_eq!(resolved.light_secs, 30);
        assert_eq!(resolved.full_secs, 300);
        assert_eq!(resolved.rollup_secs, 3_600);
        assert_eq!(resolved.retention_days, 7);
        assert_eq!(resolved.snapshot_retention_days, 1);
        assert_eq!(resolved.query_timeout_ms, 250);
        assert_eq!(resolved.max_projects, 1);
        assert_eq!(resolved.advice.cooldown_secs, 60);
        assert_eq!(resolved.advice.max_per_day, 1);
        assert_eq!(resolved.advice.auto_ingest_max_per_day, 100);
        assert_eq!(warnings.len(), 10, "{warnings:?}");
    }

    /// WQ-14 T0.1: an unknown mode never enables automatic actions.
    #[test]
    fn health_unknown_mode_degrades_to_advise() {
        let health = HealthConfig {
            advice: HealthAdviceConfig {
                mode: "autosafe".into(),
                ..HealthAdviceConfig::default()
            },
            notify: HealthNotifyConfig {
                footer_severity: "fatal".into(),
                ..HealthNotifyConfig::default()
            },
            ..HealthConfig::default()
        };
        let (resolved, warnings) = health.resolve();
        assert_eq!(resolved.advice.mode, "advise");
        assert_eq!(resolved.notify.footer_severity, "error");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    /// WQ-14 T0.1: the stock config is a normalization no-op.
    #[test]
    fn health_stock_config_is_a_noop() {
        let mut cfg = default_config();
        let before = cfg.health.clone();
        normalize_health(&mut cfg);
        assert_eq!(cfg.health, before);
        assert_eq!(cfg.health.advice.mode, "auto_safe");
        assert!(cfg.health.enabled);
    }

    // ── WQ-12 T0.1: `memory.capture` contract ────────────────────────────

    /// The capture contract ships with the product default `hybrid`; every
    /// other default matches spec §11.
    #[test]
    fn memory_capture_config_defaults() {
        let cfg = default_config();
        let capture = &cfg.memory.capture;
        assert_eq!(capture.mode, "hybrid", "T2.1 flipped the default");
        assert_eq!(capture.max_delta_chars, 16_000);
        assert_eq!(capture.max_turns, 12);
        assert_eq!(capture.retention_days, 14);
        assert!(capture.redact);
        assert_eq!(capture.policy_version, "capture_policy.v1");
        assert_eq!(capture.fast_path.min_files_changed, 1);
        assert_eq!(capture.fast_path.min_tool_calls, 2);
        assert!(capture.fast_path.require_completed);
        assert_eq!(capture.fast_path.signals, default_capture_signals());
        assert_eq!(capture.keywords, default_capture_keywords());
        assert_eq!(
            capture.keywords,
            vec![
                "remember",
                "decision",
                "rule",
                "constraint",
                "never",
                "always",
                "from now on",
                "ricorda",
                "decisione",
                "regola",
                "vincolo",
                "mai",
                "sempre",
                "da ora in poi"
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
    }

    /// Back-compat: a config without `memory.capture` loads the defaults.
    #[test]
    fn memory_capture_block_is_optional() {
        let memory: MemoryConfig =
            serde_json::from_str(r#"{"projection_enabled": true}"#).expect("legacy memory block");
        assert_eq!(memory.capture, MemoryCaptureConfig::default());
        assert_eq!(memory.capture.mode, "hybrid");

        let cfg: Config = serde_json::from_str("{}").expect("empty config");
        assert_eq!(cfg.memory.capture, MemoryCaptureConfig::default());
    }

    /// Partial overrides keep the untouched defaults.
    #[test]
    fn memory_capture_partial_override_keeps_defaults() {
        let capture: MemoryCaptureConfig = serde_json::from_str(
            r#"{
                "mode": "hybrid",
                "max_turns": 6,
                "fast_path": {"min_tool_calls": 4, "signals": ["file_edit", "bogus"]},
                "keywords": ["remember"]
            }"#,
        )
        .expect("partial capture block");
        assert_eq!(capture.mode, "hybrid");
        assert_eq!(capture.max_turns, 6);
        assert_eq!(capture.max_delta_chars, 16_000);
        assert!(capture.redact);
        assert_eq!(capture.fast_path.min_tool_calls, 4);
        assert_eq!(capture.fast_path.min_files_changed, 1);
        assert_eq!(
            capture.fast_path.signals,
            vec!["file_edit".to_string(), "bogus".to_string()],
            "canonicalization happens in capture_policy, not in the raw config"
        );
        assert_eq!(capture.keywords, vec!["remember".to_string()]);
    }

    /// Round-trip: serialize → parse is lossless (settings UI/API use the
    /// same shape).
    #[test]
    fn memory_capture_round_trip() {
        let capture = MemoryCaptureConfig::default();
        let json = serde_json::to_string(&capture).expect("serialize");
        let back: MemoryCaptureConfig = serde_json::from_str(&json).expect("parse");
        assert_eq!(back, capture);
    }

    /// WQ-12 T0.1/T2.1: the operational defaults live in `config_master.json`
    /// too, so a fresh install matches the code (consolidation/observations
    /// on, dynamics shadow, capture hybrid).
    #[test]
    fn config_master_matches_operational_defaults() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config_master.json");
        let raw = std::fs::read_to_string(path).expect("config_master.json is readable");
        let cfg: Config = serde_json::from_str(&raw).expect("config_master.json parses");
        assert_eq!(cfg.memory.capture, MemoryCaptureConfig::default());
        assert_eq!(cfg.memory.dynamics, MemoryDynamicsConfig::default());
        assert_eq!(cfg.ai.consolidation, ConsolidationConfig::default());
        assert_eq!(cfg.ai.observations, ObservationsConfig::default());
        assert!(cfg.ai.consolidation.enabled);
        assert!(cfg.ai.observations.enabled);
        assert!(cfg.memory.dynamics.enabled);
        assert_eq!(cfg.memory.dynamics.mode, "shadow");
        assert_eq!(cfg.memory.capture.mode, "hybrid");
    }

    // ── WQ-10 T0.2: `db.*` / `runtime.*` topology config ──────────────────

    /// WQ-10 T0.2: every new key ships at the pre-WQ-10 behavior —
    /// `db.mode=embedded`, `db.required=true`, `runtime.role=all`, all six
    /// duties, `auto` off/empty. T0.1 falsified H1, so this is config-only.
    #[test]
    fn db_and_runtime_config_defaults() {
        let cfg = default_config();
        assert_eq!(cfg.db.mode, "embedded");
        assert!(cfg.db.required);
        assert_eq!(cfg.runtime.role, "all");
        assert_eq!(
            cfg.runtime.worker.duties,
            default_runtime_duties(),
            "default = all six duties (today's worker set)"
        );
        assert_eq!(
            cfg.runtime.worker.duties,
            vec![
                "consolidation".to_string(),
                "notifications".to_string(),
                "polling".to_string(),
                "batch".to_string(),
                "indexing".to_string(),
                "health".to_string(),
            ]
        );
        assert!(cfg.runtime.auto.capabilities.is_empty());
        assert!(!cfg.runtime.auto.allow_heavy);
        assert!(cfg.runtime.auto.affinity.repos.is_empty());
        // WQ-10 T1.2: leases are opt-in; the schema owner flag is ready but
        // inert until `enabled=true`.
        assert!(!cfg.runtime.leases.enabled);
        assert!(cfg.runtime.leases.schema_owner);
        assert_eq!(cfg.runtime.leases.lease_secs, RUNTIME_LEASE_SECS_DEFAULT);
        assert_eq!(
            cfg.runtime.leases.heartbeat_secs,
            RUNTIME_LEASE_HEARTBEAT_DEFAULT
        );
    }

    /// WQ-10 T1.2: the E16-compatible clamps keep a typo from producing a
    /// lease that is too short or a heartbeat at/after expiry.
    #[test]
    fn runtime_lease_config_clamps() {
        let (lease, heartbeat, warnings) = RuntimeLeaseConfig {
            lease_secs: 1,
            heartbeat_secs: 0,
            ..RuntimeLeaseConfig::default()
        }
        .resolve();
        assert_eq!(lease, RUNTIME_LEASE_SECS_MIN);
        assert_eq!(heartbeat, 1);
        assert_eq!(warnings.len(), 2);

        let (lease, heartbeat, warnings) = RuntimeLeaseConfig {
            lease_secs: 10_000,
            heartbeat_secs: 9_999,
            ..RuntimeLeaseConfig::default()
        }
        .resolve();
        assert_eq!(lease, RUNTIME_LEASE_SECS_MAX);
        assert_eq!(heartbeat, RUNTIME_LEASE_SECS_MAX / 2);
        assert_eq!(warnings.len(), 2);

        let (lease, heartbeat, warnings) = RuntimeLeaseConfig::default().resolve();
        assert_eq!(lease, 30);
        assert_eq!(heartbeat, 10);
        assert!(warnings.is_empty());
    }

    /// WQ-10 T0.2: the nested blocks overlay like every other `#[serde(default)]`
    /// struct; partial objects keep the missing keys at their defaults.
    #[test]
    fn db_and_runtime_config_overrides() {
        let cfg: Config = serde_json::from_str(
            r#"{
                "db": {"mode": "remote", "required": false},
                "runtime": {
                    "role": "worker",
                    "leases": {
                        "enabled": true,
                        "schema_owner": false,
                        "lease_secs": 45,
                        "heartbeat_secs": 15
                    },
                    "worker": {"duties": ["consolidation", "indexing"]},
                    "auto": {
                        "capabilities": ["worker"],
                        "allow_heavy": true,
                        "affinity": {"repos": ["acme/api"]}
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.db.mode, "remote");
        assert!(!cfg.db.required);
        assert_eq!(cfg.runtime.role, "worker");
        assert_eq!(
            cfg.runtime.worker.duties,
            vec!["consolidation".to_string(), "indexing".to_string()]
        );
        assert_eq!(cfg.runtime.auto.capabilities, vec!["worker".to_string()]);
        assert!(cfg.runtime.auto.allow_heavy);
        assert_eq!(
            cfg.runtime.auto.affinity.repos,
            vec!["acme/api".to_string()]
        );
        assert!(cfg.runtime.leases.enabled);
        assert!(!cfg.runtime.leases.schema_owner);
        assert_eq!(cfg.runtime.leases.lease_secs, 45);
        assert_eq!(cfg.runtime.leases.heartbeat_secs, 15);

        // Partial `db` object: `required` keeps its default.
        let cfg: Config = serde_json::from_str(r#"{"db": {"mode": "remote"}}"#).unwrap();
        assert_eq!(cfg.db.mode, "remote");
        assert!(cfg.db.required);
    }

    /// WQ-10 T0.2: a config without the new blocks (or with empty objects)
    /// loads the defaults — the legacy flat `db_*` keys are untouched.
    #[test]
    fn db_and_runtime_missing_blocks_back_compat() {
        let cfg: Config = serde_json::from_str(
            r#"{"db_url": "ws://db:8000/rpc", "db_namespace": "team", "port": 4040}"#,
        )
        .unwrap();
        assert_eq!(cfg.db, DbConfig::default());
        assert_eq!(cfg.runtime, RuntimeConfig::default());
        assert_eq!(cfg.db_url, "ws://db:8000/rpc");
        assert_eq!(cfg.db_namespace, "team");

        let empty: Config = serde_json::from_str(r#"{"db": {}, "runtime": {}}"#).unwrap();
        assert_eq!(empty.db, DbConfig::default());
        assert_eq!(empty.runtime, RuntimeConfig::default());
    }

    /// WQ-10 T0.2: unknown mode/role/duty/capability values warn and fall
    /// back; an empty value is the default and produces no warning.
    #[test]
    fn topology_resolution_warns_and_falls_back() {
        // db.mode
        let (mode, warnings) = DbConfig {
            mode: "Remote".into(),
            ..Default::default()
        }
        .resolve_mode();
        assert_eq!(mode, DbMode::Remote);
        assert!(warnings.is_empty());

        let (mode, warnings) = DbConfig {
            mode: "bogus".into(),
            ..Default::default()
        }
        .resolve_mode();
        assert_eq!(mode, DbMode::Embedded);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("db.mode"), "{warnings:?}");

        let (mode, warnings) = DbConfig {
            mode: String::new(),
            ..Default::default()
        }
        .resolve_mode();
        assert_eq!(mode, DbMode::Embedded);
        assert!(warnings.is_empty());

        // runtime.role
        let (role, warnings) = RuntimeConfig {
            role: " AUTO ".into(),
            ..Default::default()
        }
        .resolve_role();
        assert_eq!(role, RuntimeRole::Auto);
        assert!(warnings.is_empty());

        let (role, warnings) = RuntimeConfig {
            role: "godmode".into(),
            ..Default::default()
        }
        .resolve_role();
        assert_eq!(role, RuntimeRole::All);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("runtime.role"), "{warnings:?}");

        // runtime.worker.duties: unknown entries are filtered, duplicates
        // dropped, order preserved.
        let (duties, warnings) = RuntimeWorkerConfig {
            duties: vec![
                " indexing ".into(),
                "bogus".into(),
                "batch".into(),
                "batch".into(),
            ],
        }
        .resolve_duties();
        assert_eq!(duties, vec!["indexing".to_string(), "batch".to_string()]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("bogus"), "{warnings:?}");

        // Every duty unknown → the full default list.
        let (duties, warnings) = RuntimeWorkerConfig {
            duties: vec!["bogus".into(), "nope".into()],
        }
        .resolve_duties();
        assert_eq!(duties, default_runtime_duties());
        assert_eq!(warnings.len(), 3, "two unknown names + the fallback");

        // Explicit empty list stays empty (a `role=mcp` process can disable
        // every duty).
        let (duties, warnings) = RuntimeWorkerConfig { duties: Vec::new() }.resolve_duties();
        assert!(duties.is_empty());
        assert!(warnings.is_empty());

        // runtime.auto.capabilities: unknown names are dropped.
        let (capabilities, warnings) = RuntimeAutoConfig {
            capabilities: vec!["mcp".into(), "bogus".into(), "worker".into(), "mcp".into()],
            ..Default::default()
        }
        .resolve_capabilities();
        assert_eq!(capabilities, vec!["mcp".to_string(), "worker".to_string()]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("bogus"), "{warnings:?}");
    }

    /// WQ-10 T0.2: the blocks survive a serde round-trip (settings API uses
    /// the same shape).
    #[test]
    fn db_and_runtime_round_trip() {
        let db = DbConfig {
            mode: "remote".into(),
            required: false,
        };
        let json = serde_json::to_string(&db).unwrap();
        assert_eq!(serde_json::from_str::<DbConfig>(&json).unwrap(), db);

        let runtime = RuntimeConfig {
            role: "auto".into(),
            leases: RuntimeLeaseConfig {
                enabled: true,
                schema_owner: false,
                lease_secs: 45,
                heartbeat_secs: 15,
            },
            worker: RuntimeWorkerConfig {
                duties: vec!["batch".into()],
            },
            auto: RuntimeAutoConfig {
                capabilities: vec!["worker".into()],
                allow_heavy: true,
                affinity: RuntimeAffinityConfig {
                    repos: vec!["acme/api".into()],
                },
            },
        };
        let json = serde_json::to_string(&runtime).unwrap();
        assert_eq!(
            serde_json::from_str::<RuntimeConfig>(&json).unwrap(),
            runtime
        );

        // The default block round-trips too (no key is lost by serialization).
        let json = serde_json::to_string(&RuntimeConfig::default()).unwrap();
        assert_eq!(
            serde_json::from_str::<RuntimeConfig>(&json).unwrap(),
            RuntimeConfig::default()
        );
    }

    // ── WQ-11 T0.2: additive `log_ingestion.*` config ─────────────────────

    /// WQ-11 T0.2: every new key ships at today's behavior — `http.mode=sync`
    /// keeps the legacy upload path, no spool, conservative stream bounds,
    /// version-aware/review off, no naming templates, 5 s sink timeout.
    #[test]
    fn log_ingestion_config_defaults() {
        let cfg = default_config();
        assert!(!cfg.log_ingestion.http.enabled);
        assert!(cfg.log_ingestion.http.api_key.is_empty());
        assert_eq!(cfg.log_ingestion.http.mode, "sync");
        assert!(cfg.log_ingestion.http.keys.is_empty());

        assert_eq!(cfg.log_ingestion.spool.mode, "direct");
        assert!(cfg.log_ingestion.spool.dir.is_empty());
        assert_eq!(cfg.log_ingestion.spool.quota_bytes, 512 * 1024 * 1024);
        assert!(cfg.log_ingestion.spool.fsync);
        assert_eq!(cfg.log_ingestion.spool.rotate, "daily");
        assert_eq!(
            cfg.log_ingestion.spool.rotate_max_bytes,
            LOG_SPOOL_ROTATE_MAX_BYTES_DEFAULT
        );

        assert_eq!(cfg.log_ingestion.stream.max_batch, 1000);
        assert_eq!(cfg.log_ingestion.stream.max_line, 64 * 1024);
        assert_eq!(cfg.log_ingestion.stream.max_body, 8 * 1024 * 1024);

        assert!(!cfg.log_ingestion.version_aware.enabled);
        assert!(!cfg.log_ingestion.review.enabled);
        assert!(cfg.log_ingestion.naming.templates.is_empty());
        assert_eq!(cfg.log_ingestion.sink.timeout_ms, 5000);
        assert!(cfg.log_ingestion.polling.is_empty());

        // WQ-11 T1.4: dedupe + claim are on by default.
        assert!(cfg.log_ingestion.coordination.idempotency);
        assert_eq!(
            cfg.log_ingestion.coordination.idempotency_ttl_secs,
            LOG_IDEMPOTENCY_TTL_SECS_DEFAULT
        );
        assert!(cfg.log_ingestion.coordination.notification_claim);
        assert_eq!(
            cfg.log_ingestion.coordination.notification_claim_lease_secs,
            LOG_NOTIFICATION_CLAIM_LEASE_SECS_DEFAULT
        );
    }

    /// WQ-11 T0.2: full JSON override of every additive key.
    #[test]
    fn log_ingestion_config_overrides() {
        let cfg: Config = serde_json::from_str(
            r#"{
                "log_ingestion": {
                    "http": {
                        "enabled": true,
                        "api_key": "legacy-key",
                        "mode": "async",
                        "keys": [
                            {"key": "k1", "project": "acme/api", "rate_limit": 60},
                            {"key": "k2", "project": "acme/web", "rate_limit": 0}
                        ]
                    },
                    "spool": {
                        "mode": "spool",
                        "dir": "C:/spool",
                        "quota_bytes": 1048576,
                        "fsync": false,
                        "rotate": "size",
                        "rotate_max_bytes": 4096
                    },
                    "stream": {"max_batch": 10, "max_line": 1024, "max_body": 2048},
                    "version_aware": {"enabled": true},
                    "review": {"enabled": true},
                    "naming": {"templates": ["{project}/{env}/{service}.log"]},
                    "sink": {"timeout_ms": 250},
                    "coordination": {
                        "idempotency": false,
                        "idempotency_ttl_secs": 120,
                        "notification_claim": false,
                        "notification_claim_lease_secs": 300
                    }
                }
            }"#,
        )
        .unwrap();
        let logs = &cfg.log_ingestion;
        assert!(logs.http.enabled);
        assert_eq!(logs.http.api_key, "legacy-key");
        assert_eq!(logs.http.mode, "async");
        assert_eq!(logs.http.keys.len(), 2);
        assert_eq!(logs.http.keys[0].key.get(), "k1");
        assert_eq!(logs.http.keys[0].project, "acme/api");
        assert_eq!(logs.http.keys[0].rate_limit, 60);
        assert_eq!(logs.http.keys[1].rate_limit, 0);

        assert_eq!(logs.spool.mode, "spool");
        assert_eq!(logs.spool.dir, "C:/spool");
        assert_eq!(logs.spool.quota_bytes, 1_048_576);
        assert!(!logs.spool.fsync);
        assert_eq!(logs.spool.rotate, "size");
        assert_eq!(logs.spool.rotate_max_bytes, 4096);

        assert_eq!(logs.stream.max_batch, 10);
        assert_eq!(logs.stream.max_line, 1024);
        assert_eq!(logs.stream.max_body, 2048);

        assert!(logs.version_aware.enabled);
        assert!(logs.review.enabled);
        assert_eq!(
            logs.naming.templates,
            vec!["{project}/{env}/{service}.log".to_string()]
        );
        assert_eq!(logs.sink.timeout_ms, 250);
        assert!(!logs.coordination.idempotency);
        assert_eq!(logs.coordination.idempotency_ttl_secs, 120);
        assert!(!logs.coordination.notification_claim);
        assert_eq!(logs.coordination.notification_claim_lease_secs, 300);
    }

    /// WQ-11 T1.4: the TTL/lease clamps warn and stay in range.
    #[test]
    fn log_coordination_clamps() {
        let coordination = LogCoordinationConfig {
            idempotency_ttl_secs: 1,
            notification_claim_lease_secs: 99_999,
            ..LogCoordinationConfig::default()
        };
        let (ttl, lease, warnings) = coordination.resolve();
        assert_eq!(ttl, 60);
        assert_eq!(lease, 3_600);
        assert_eq!(warnings.len(), 2, "one warning per clamped value");

        let stock = LogCoordinationConfig::default();
        let (ttl, lease, warnings) = stock.resolve();
        assert_eq!(ttl, LOG_IDEMPOTENCY_TTL_SECS_DEFAULT);
        assert_eq!(lease, LOG_NOTIFICATION_CLAIM_LEASE_SECS_DEFAULT);
        assert!(warnings.is_empty());
    }

    /// WQ-11 T0.2: a legacy `log_ingestion` block (only `http.enabled` /
    /// `api_key`, or no block at all) loads the new defaults.
    #[test]
    fn log_ingestion_missing_blocks_back_compat() {
        let cfg: Config =
            serde_json::from_str(r#"{"log_ingestion": {"http": {"enabled": true}}}"#).unwrap();
        assert!(cfg.log_ingestion.http.enabled);
        assert_eq!(cfg.log_ingestion.http.mode, "sync");
        assert_eq!(cfg.log_ingestion.spool, LogSpoolConfig::default());
        assert_eq!(cfg.log_ingestion.stream, LogStreamConfig::default());
        assert_eq!(
            cfg.log_ingestion.version_aware,
            LogVersionAwareConfig::default()
        );
        assert_eq!(cfg.log_ingestion.review, LogReviewConfig::default());
        assert_eq!(cfg.log_ingestion.naming, LogNamingConfig::default());
        assert_eq!(cfg.log_ingestion.sink, LogSinkConfig::default());

        let cfg: Config = serde_json::from_str(r#"{"port": 4040}"#).unwrap();
        assert_eq!(cfg.log_ingestion, LogIngestionConfig::default());

        // A partial `http` object keeps `api_key`/`enabled` at their defaults.
        let cfg: Config = serde_json::from_str(r#"{"log_ingestion": {"http": {}}}"#).unwrap();
        assert!(!cfg.log_ingestion.http.enabled);
        assert!(cfg.log_ingestion.http.api_key.is_empty());
        assert_eq!(cfg.log_ingestion.http.mode, "sync");
    }

    /// WQ-11 T0.2: unknown `http.mode`/`spool.mode`/`spool.rotate` values warn
    /// and fall back to the legacy-safe defaults.
    #[test]
    fn log_ingestion_resolution_warns_and_falls_back() {
        let (mode, warnings) = HTTPIngestionConfig {
            mode: "ASYNC".into(),
            ..Default::default()
        }
        .resolve_mode();
        assert_eq!(mode, LogHttpMode::Async);
        assert!(warnings.is_empty());

        let (mode, warnings) = HTTPIngestionConfig {
            mode: "streaming".into(),
            ..Default::default()
        }
        .resolve_mode();
        assert_eq!(mode, LogHttpMode::Sync);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("log_ingestion.http.mode"),
            "{warnings:?}"
        );

        let (mode, warnings) = LogSpoolConfig {
            mode: "bogus".into(),
            ..Default::default()
        }
        .resolve_mode();
        assert_eq!(mode, LogSpoolMode::Direct);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("spool.mode"), "{warnings:?}");

        let (rotate, warnings) = LogSpoolConfig {
            rotate: "weekly".into(),
            ..Default::default()
        }
        .resolve_rotate();
        assert_eq!(rotate, LogSpoolRotate::Daily);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("spool.rotate"), "{warnings:?}");

        // Empty values are the defaults (no warning).
        let (mode, warnings) = HTTPIngestionConfig {
            mode: String::new(),
            ..Default::default()
        }
        .resolve_mode();
        assert_eq!(mode, LogHttpMode::Sync);
        assert!(warnings.is_empty());
    }

    /// WQ-11 T0.2: the block survives a serde round-trip (defaults and an
    /// explicit non-default instance).
    #[test]
    fn log_ingestion_round_trip() {
        let default = LogIngestionConfig::default();
        let json = serde_json::to_string(&default).unwrap();
        assert_eq!(
            serde_json::from_str::<LogIngestionConfig>(&json).unwrap(),
            default
        );

        let custom = LogIngestionConfig {
            http: HTTPIngestionConfig {
                enabled: true,
                api_key: "legacy".into(),
                mode: "async".into(),
                keys: vec![LogIngestionKeyConfig {
                    key: Redacted::new("k".to_string()),
                    project: "acme/api".into(),
                    rate_limit: 30,
                }],
            },
            polling: Vec::new(),
            spool: LogSpoolConfig {
                mode: "spool".into(),
                dir: "spool".into(),
                quota_bytes: 1,
                fsync: false,
                rotate: "off".into(),
                rotate_max_bytes: 4096,
            },
            stream: LogStreamConfig {
                max_batch: 1,
                max_line: 2,
                max_body: 3,
            },
            version_aware: LogVersionAwareConfig {
                enabled: true,
                data_heuristic: false,
            },
            review: LogReviewConfig { enabled: true },
            naming: LogNamingConfig {
                templates: vec!["{project}.log".into()],
            },
            sink: LogSinkConfig { timeout_ms: 1 },
            coordination: LogCoordinationConfig {
                idempotency: false,
                idempotency_ttl_secs: 120,
                notification_claim: false,
                notification_claim_lease_secs: 300,
            },
        };
        let json = serde_json::to_string(&custom).unwrap();
        assert_eq!(
            serde_json::from_str::<LogIngestionConfig>(&json).unwrap(),
            custom
        );
    }

    /// WQ-10/WQ-11 T0.2: the shipped `config_master.json` carries the full
    /// default blocks, so the sample config and the code defaults cannot
    /// drift.
    #[test]
    fn config_master_matches_topology_and_log_ingestion_defaults() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config_master.json");
        let raw = std::fs::read_to_string(path).expect("config_master.json is readable");
        let cfg: Config = serde_json::from_str(&raw).expect("config_master.json parses");
        assert_eq!(cfg.db, DbConfig::default());
        assert_eq!(cfg.runtime, RuntimeConfig::default());
        assert_eq!(cfg.log_ingestion.http, HTTPIngestionConfig::default());
        assert_eq!(cfg.log_ingestion.spool, LogSpoolConfig::default());
        assert_eq!(cfg.log_ingestion.stream, LogStreamConfig::default());
        assert_eq!(
            cfg.log_ingestion.version_aware,
            LogVersionAwareConfig::default()
        );
        assert_eq!(cfg.log_ingestion.review, LogReviewConfig::default());
        assert_eq!(cfg.log_ingestion.naming, LogNamingConfig::default());
        assert_eq!(cfg.log_ingestion.sink, LogSinkConfig::default());
        assert_eq!(
            cfg.log_ingestion.coordination,
            LogCoordinationConfig::default()
        );
    }

    /// WQ-10/WQ-11 T0.2: normalizing a stock config is a no-op - the
    /// defaults resolve to themselves (default/no-op evidence).
    #[test]
    fn topology_and_log_ingestion_normalization_is_a_no_op_on_defaults() {
        let mut cfg = default_config();
        let before = cfg.clone();
        normalize_topology(&mut cfg);
        normalize_log_ingestion(&mut cfg);
        normalize_health(&mut cfg);
        assert_eq!(cfg, before);
    }
}
