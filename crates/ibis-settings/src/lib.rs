//! ibis-settings — the configuration engine, HTTP settings API, embedded
//! settings SPA and the plugin-mode ephemeral loopback server (
//! `internal/settings`: , , , web/).
//!
//! Surface (the contract):
//! - [`engine`]: hardware probe (F-003: 64-bit VRAM via the Windows registry
//!   instead of the uint32-capped WMI `AdapterRAM`), model-tier selection,
//!   recommendations, the WQ-8 endpoint/agent registry views and the validated
//!   `ApplyPatch` engine with per-field diffs.
//! - [`http`]: `GET/POST /api/v1/settings`, the loopback action routes
//!   (endpoint test, agent detect/test/models/usage/login, migration) and the
//!   memory list/export/share endpoints — an axum [`Router`](axum::Router)
//!   with **absolute** paths that `ibis_httpserver::mux::handler` merges
//!   (`mux.Handle without StripPrefix).
//! - [`ui`]: the carried SPA embedded via `include_dir` (D13) — a Router with
//!   **relative** routes nested under `/settings/` with the prefix stripped.
//! - [`ephemeral`]: loopback-only settings server with one-shot URL token →
//!   session cookie, 20-min idle shutdown and the 2s post-apply stop, used
//!   when runtime_mode=plugin (stdio has no HTTP).
//!
//! Deliberate deltas (D15, rows K-01..): the remaining credential
//! fields are masked in GET responses; the apply body is size-capped; the
//! probe fallback order is config port first, then 3030/3031 (F-004).

pub mod engine;
pub mod ephemeral;
pub mod gpu;
pub mod http;
pub mod ui;

pub use engine::{
    agent_backend_view, agent_backend_views, agent_settings_map, apply, apply_patch, apply_preset,
    backend_settings_from_config, default_model_for_tier, detect_agents_blocking,
    detect_environment_blocking, detect_local_endpoints, detect_local_endpoints_blocking,
    diagnostics, embedding_probe, endpoint_view, endpoint_views, http_endpoint_provider,
    invalidate_detection_cache, mask_secret, masked_endpoint, merge_patches, migration_preview,
    onboarding, patch_from_choices, preset_patch, probe, probe_blocking, probe_with, recommend,
    resolve_local_model, resolve_tier_models, restart_required, tier_for, AgentBackendView,
    AgentBackendsPatch, ApplyPatch, AuthView, DefaultsPatch, DetectionCache, DetectionView,
    DiffEntry, EmbeddingPatch, EmbeddingProbe, EndpointsPatch, EnvironmentDetection, FieldRec,
    GeminiKeysPatch, HardwareReport, HealthView, LoginFlowView, MigrationPreview, ModelInfoView,
    OnboardingProbe, Preset, Recommendations, Tier, UsageView, UserChoices, ValidationError,
    DETECTION_CACHE_TTL,
};
pub use ephemeral::{
    ensure_ephemeral, ensure_ephemeral_with_memory, ensure_ephemeral_with_memory_and_apply,
    open_settings_url, open_settings_url_with_memory, open_settings_url_with_state,
    probe_personal_settings, refresh_ephemeral_store_dimension, stop_ephemeral, SettingsError,
    EPHEMERAL_IDLE_TIMEOUT, EPHEMERAL_SHUTDOWN_GRACE, TOKEN_HEADER,
};
pub use http::{
    open_url, settings_api_router, settings_api_router_with_hooks,
    settings_api_router_with_on_change, ApplyFuture, ApplyHook, ApprovalRequestView,
    ApprovalService, MemoryApiError, MemoryService, SearchMemoryAdapter, MAX_APPLY_BODY_BYTES,
};
pub use ui::settings_ui_router;
