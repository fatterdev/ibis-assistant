//! Settings HTTP API.
//!
//! Contract:
//! - `GET /api/v1/settings` → `{probe, summary, fields, config, endpoints,
//!   agent_backends, onboarding, migration, diagnostics}` with all secrets
//!   masked;
//! - `POST /api/v1/settings` → accepts the legacy `ApplyBody` fields **or** an
//!   `{endpoints, agent_backends, defaults, embedding}` patch, validates it,
//!   writes `config.json`, awaits the hot-reload hook and returns
//!   `{ok, path, diff, restart_required, warnings}`;
//! - actions (loopback-only, same body cap/token): endpoint test, agent
//!   detection/test/models/usage, the parkable login flow and the first-run
//!   preset (`POST /api/v1/settings/preset`, WQ-8 A1);
//! - `POST /api/v1/settings/migrate` → applies the in-memory legacy migration;
//! - `GET /api/v1/settings/memory` → `{available, memories[]}` with
//!   kind/status/visibility/limit filters; `available:false` when the DB is
//!   down;
//! - `GET /api/v1/settings/memory/export` → `ibis-memories.json` attachment,
//!   default limit 1000;
//! - `POST /api/v1/settings/memory/share` → `{id, visibility: personal|team}`,
//!   owner-only promotion;
//! - `GET /api/v1/settings/approvals` → `{pending, available, loopback_only}`
//!   and `POST /api/v1/settings/approvals/respond`
//!   `{task_id, request_id, allow}` → `{ok}` (WQ-8 S6; loopback-only).
//!
//! The API [`Router`] uses **absolute** paths — `ibis-httpserver` merges it
//! (`mux.Handle("/api/v1/settings", …)` without StripPrefix). The UI router
//! ([`crate::ui::settings_ui_router`]) exposes **relative** routes (`/` =
//! index.html) and is nested with the `/settings/` prefix stripped.
//!
//! Actor semantics: `X-Ibis-Actor` is trusted only from loopback peers; remote
//! peers carry the remote-untrusted marker so personal memories stay
//! protected. When the mux auth middleware already stamped [`Credentials`] the
//! handler reuses it; standalone mounts (ephemeral server) derive it from the
//! peer address.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use ibis_agents::{AgentError, AgentRegistry};
use ibis_ai::AIProvider;
use ibis_core::auth::Credentials;
use ibis_core::config::{Config, EndpointAuth, EndpointKind};
use ibis_search::memory::{Memory, MemoryListParams, MemoryUpdateParams};
use ibis_search::ActorContext;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::engine::{self, mask_secret, ApplyPatch, DiffEntry, Recommendations, ValidationError};

/// POST body cap for the apply endpoint (SEC fix: read the body unbounded —
/// `io.ReadAll` at ; the settings JSON is small, 1 MiB is
/// generous).
pub const MAX_APPLY_BODY_BYTES: usize = 1024 * 1024;

/// Future returned by the hot-reload hook (`rebuild_ai` + ticketing reload).
pub type ApplyFuture = Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

/// Async apply hook: awaited by the POST so `restart_required` is honest.
pub type ApplyHook = Arc<dyn Fn() -> ApplyFuture + Send + Sync>;

/// `OpenURL : `base` without trailing slashes + `/settings/`.
pub fn open_url(base: &str) -> String {
    format!("{}/settings/", base.trim_end_matches('/'))
}

/// Errors surfaced by the memory endpoints. The handler matched the
/// "database not connected" substring ; the Rust port is typed.
#[derive(Debug, thiserror::Error)]
pub enum MemoryApiError {
    #[error("database not connected")]
    DatabaseNotConnected,
    #[error("{0}")]
    Other(String),
}

impl MemoryApiError {
    fn from_search(err: ibis_search::SearchError) -> Self {
        let text = err.to_string();
        if matches!(err, ibis_search::SearchError::DatabaseNotConnected)
            || text.to_lowercase().contains("database not connected")
        {
            MemoryApiError::DatabaseNotConnected
        } else {
            MemoryApiError::Other(text)
        }
    }
}

/// The subset of the search service used by the Settings memory browser
/// (`MemoryService interface). `actor` carries the request
/// identity passed through `context.Context`.
#[async_trait]
pub trait MemoryService: Send + Sync {
    async fn list_memories(
        &self,
        actor: &ActorContext,
        params: MemoryListParams,
    ) -> Result<Vec<Memory>, MemoryApiError>;

    /// Variadic actor tail mirrors `MemoryShare(ctx, id, actors ...string).
    async fn memory_share(
        &self,
        actor: &ActorContext,
        id: &str,
        actors: &[String],
    ) -> Result<(), MemoryApiError>;

    async fn memory_update(
        &self,
        actor: &ActorContext,
        params: MemoryUpdateParams,
    ) -> Result<(), MemoryApiError>;
}

/// Adapter over the live search service ( passed a `*search.Service` that
/// satisfies the interface directly; Rust bridges through this wrapper).
#[derive(Clone)]
pub struct SearchMemoryAdapter(pub Arc<ibis_search::SearchService>);

#[async_trait]
impl MemoryService for SearchMemoryAdapter {
    async fn list_memories(
        &self,
        actor: &ActorContext,
        params: MemoryListParams,
    ) -> Result<Vec<Memory>, MemoryApiError> {
        self.0
            .list_memories(actor, params)
            .await
            .map_err(MemoryApiError::from_search)
    }

    async fn memory_share(
        &self,
        actor: &ActorContext,
        id: &str,
        actors: &[String],
    ) -> Result<(), MemoryApiError> {
        self.0
            .memory_share(actor, id, actors)
            .await
            .map_err(MemoryApiError::from_search)
    }

    async fn memory_update(
        &self,
        actor: &ActorContext,
        params: MemoryUpdateParams,
    ) -> Result<(), MemoryApiError> {
        self.0
            .update_memory(actor, params)
            .await
            .map_err(MemoryApiError::from_search)
    }
}

/// One pending delegated-run approval, as exposed by the settings API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequestView {
    pub task_id: String,
    pub request_id: String,
    pub backend: String,
    /// `agent_turn` for the coarse delegated-run gate, or a vendor tool name.
    pub tool: String,
    pub args_summary: String,
    /// Unix epoch milliseconds when the request was parked.
    pub created_at_ms: u64,
    /// Milliseconds left before the request is denied automatically.
    pub expires_in_ms: u64,
    /// WQ-8 A7: vendor-reported input tokens accumulated by the run before this
    /// turn (0 when the vendor reported none).
    #[serde(default)]
    pub usage_input_tokens: u64,
    /// WQ-8 A7: vendor-reported output tokens accumulated before this turn.
    #[serde(default)]
    pub usage_output_tokens: u64,
    /// WQ-8 A7: `usage_input_tokens + usage_output_tokens` as reported.
    #[serde(default)]
    pub usage_total_tokens: u64,
    /// WQ-8 A7: reported cost in USD, `None` when the vendor exposes no cost
    /// (never estimated).
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

/// WQ-8 S6: the loopback approval queue behind the Approvals screen. The
/// implementation lives in `ibis-server` (`approvals.rs`); this trait keeps
/// `ibis-settings` independent of the task runtime.
pub trait ApprovalService: Send + Sync {
    fn pending(&self) -> Vec<ApprovalRequestView>;
    /// Resolves one parked request; `false` when it is unknown or expired.
    fn respond(&self, task_id: &str, request_id: &str, allow: bool) -> bool;
}

/// Shared handler state.
#[derive(Clone)]
pub struct ApiState {
    /// Live config; POST writes both the file and this shared value (
    /// `*cfg = *out` at — a data race originally, locked here).
    pub cfg: Arc<RwLock<Config>>,
    pub memory: Option<Arc<dyn MemoryService>>,
    /// F0.6 dynamic tool discovery: fired after a successful POST apply (a
    /// config change) so the server lane can hot-reload the ticketing
    /// provider set and broadcast `notifications/tools/list_changed`.
    pub on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    /// WQ-8 hot reload (contracts §5.3): awaited after the config swap. A
    /// failure is reported as a warning and forces `restart_required=true`.
    pub apply: Option<ApplyHook>,
    /// WQ-8: agent registry seam (tests inject fakes; production builds it
    /// from `cfg.ai.effective_agent_backends()` per request).
    pub agent_registry: Option<Arc<AgentRegistry>>,
    /// WQ-8: the store's lifetime embedding dimension, when the caller can
    /// read it (the settings crate has no DB access).
    pub store_dimension: Option<usize>,
    /// WQ-8 S6: delegated-run approvals queue (loopback-only routes). `None`
    /// when the caller has no task runtime (plugin mode).
    pub approvals: Option<Arc<dyn ApprovalService>>,
}

impl ApiState {
    fn registry(&self, cfg: &Config) -> Arc<AgentRegistry> {
        self.agent_registry.clone().unwrap_or_else(|| {
            Arc::new(AgentRegistry::from_settings(&engine::agent_settings_map(
                &cfg.ai,
            )))
        })
    }
}

/// Builds the settings API router with absolute paths, ready to be merged
/// into `ibis_httpserver::mux::handler`.
pub fn settings_api_router(
    cfg: Arc<RwLock<Config>>,
    memory: Option<Arc<dyn MemoryService>>,
) -> Router {
    settings_api_router_with_state(ApiState {
        cfg,
        memory,
        on_change: None,
        apply: None,
        agent_registry: None,
        store_dimension: None,
        approvals: None,
    })
}

/// [`settings_api_router`] with an F0.6 config-change hook (fired after a
/// successful POST apply).
pub fn settings_api_router_with_on_change(
    cfg: Arc<RwLock<Config>>,
    memory: Option<Arc<dyn MemoryService>>,
    on_change: Arc<dyn Fn() + Send + Sync>,
) -> Router {
    settings_api_router_with_state(ApiState {
        cfg,
        memory,
        on_change: Some(on_change),
        apply: None,
        agent_registry: None,
        store_dimension: None,
        approvals: None,
    })
}

/// [`settings_api_router`] with the WQ-8 hooks: the sync config-change hook,
/// the awaited hot-reload hook, an optional registry seam and the store
/// dimension.
pub fn settings_api_router_with_hooks(
    cfg: Arc<RwLock<Config>>,
    memory: Option<Arc<dyn MemoryService>>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    apply: Option<ApplyHook>,
    agent_registry: Option<Arc<AgentRegistry>>,
    store_dimension: Option<usize>,
    approvals: Option<Arc<dyn ApprovalService>>,
) -> Router {
    settings_api_router_with_state(ApiState {
        cfg,
        memory,
        on_change,
        apply,
        agent_registry,
        store_dimension,
        approvals,
    })
}

pub(crate) fn settings_api_router_with_state(state: ApiState) -> Router {
    Router::new()
        .route(
            "/api/v1/settings",
            any(handle_settings).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/preset",
            any(handle_preset).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/endpoints/test",
            any(handle_endpoint_test).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/endpoints/models",
            any(handle_endpoint_models).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/migrate",
            any(handle_migrate).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/agents/{key}/detect",
            any(handle_agent_detect).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/agents/{key}/test",
            any(handle_agent_test).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/agents/{key}/models",
            any(handle_agent_models).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/agents/{key}/usage",
            any(handle_agent_usage).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/agents/{key}/login/start",
            any(handle_login_start).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/agents/{key}/login/status",
            any(handle_login_status).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/agents/{key}/login/complete",
            any(handle_login_complete).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/agents/{key}/login/cancel",
            any(handle_login_cancel).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/memory",
            any(handle_memory_list).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/memory/export",
            any(handle_memory_export).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/memory/share",
            any(handle_memory_share).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/approvals",
            any(handle_approvals_list).with_state(state.clone()),
        )
        .route(
            "/api/v1/settings/approvals/respond",
            any(handle_approvals_respond).with_state(state),
        )
}

/// `http.Error: text/plain body with a trailing newline + nosniff.
pub(crate) fn plain_error(status: StatusCode, msg: &str) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        format!("{msg}\n"),
    )
        .into_response()
}

/// `writeJSON
pub(crate) fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    match serde_json::to_vec(value) {
        Ok(bytes) => (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(err) => plain_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

fn validation_response(errors: Vec<ValidationError>) -> Response {
    let first = errors.first().cloned().unwrap_or(ValidationError {
        code: "invalid_patch".to_string(),
        field: String::new(),
        message: "the patch is invalid".to_string(),
        action: "Review the request body.".to_string(),
    });
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"error": first, "errors": errors}),
    )
}

fn action_error(
    status: StatusCode,
    code: &str,
    field: impl Into<String>,
    message: impl Into<String>,
    action: impl Into<String>,
) -> Response {
    json_response(
        status,
        &json!({
            "error": {
                "code": code,
                "field": field.into(),
                "message": message.into(),
                "action": action.into(),
            }
        }),
    )
}

/// Request actor context.
pub(crate) fn actor_context(req: &Request) -> ActorContext {
    if let Some(creds) = req.extensions().get::<Credentials>() {
        return ActorContext {
            actor: creds.actor.clone(),
            remote_untrusted: creds.remote_untrusted,
        };
    }
    // Standalone mounts (ephemeral server): derive from the peer address.
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.to_string())
        .unwrap_or_default();
    let actor = req
        .headers()
        .get("x-ibis-actor")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    if ibis_core::auth::is_loopback_peer(&peer) {
        ActorContext {
            actor,
            remote_untrusted: false,
        }
    } else {
        ActorContext {
            actor: None,
            remote_untrusted: true,
        }
    }
}

/// WQ-8 actions are loopback-only (contracts §5.2): they can start vendor
/// login flows and spawn local processes.
fn loopback_only(req: &Request) -> bool {
    if let Some(creds) = req.extensions().get::<Credentials>() {
        if creds.remote_untrusted {
            return false;
        }
    }
    match req.extensions().get::<ConnectInfo<SocketAddr>>() {
        Some(info) => ibis_core::auth::is_loopback_peer(&info.0.to_string()),
        // Direct router mounts (tests) and the ephemeral server (bound to
        // 127.0.0.1) have no ConnectInfo.
        None => true,
    }
}

fn method_not_allowed() -> Response {
    plain_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
}

// The error side is an axum `Response` by design; boxing it would only add
// noise to every handler call site.
#[allow(clippy::result_large_err)]
async fn read_json<T: serde::de::DeserializeOwned>(req: Request) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(req.into_body(), MAX_APPLY_BODY_BYTES)
        .await
        .map_err(|_| {
            plain_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!("Request body exceeds {MAX_APPLY_BODY_BYTES} byte limit"),
            )
        })?;
    serde_json::from_slice(&bytes)
        .map_err(|err| plain_error(StatusCode::BAD_REQUEST, &err.to_string()))
}

/// GET/POST dispatcher (`handleSettingsAPI). Also the
/// entry point for the ephemeral server, which mounts the same handler.
pub(crate) async fn handle_settings(State(st): State<ApiState>, req: Request) -> Response {
    if req.method() == Method::GET {
        handle_get(&st).await
    } else if req.method() == Method::POST {
        handle_post(&st, req).await
    } else {
        method_not_allowed()
    }
}

/// GET /api/v1/settings (`handleGet).
async fn handle_get(st: &ApiState) -> Response {
    let snapshot = st.cfg.read().expect("config lock").clone();
    let mut view = snapshot.clone();
    ibis_core::reasoning::normalize_reasoning_config(
        &mut view.ai.reasoning,
        view.gemini_default_rpm,
    );
    let probe = engine::probe(&view.ai.embedding.url).await;
    let rec: Recommendations = engine::recommend(&view, &probe);
    let onboarding = engine::onboarding_with_registry(
        &view,
        probe.ollama_reachable,
        st.store_dimension,
        st.agent_registry.as_deref(),
    )
    .await;
    let migration = engine::migration_preview(&view);
    let diagnostics = engine::diagnostics(&view);
    let endpoints = onboarding.endpoints.clone();
    let agent_backends = onboarding.agents.clone();

    // Mask secrets in the response copy . The port also
    // masks the legacy root `gemini_keys`, the log-ingestion API key, the
    // SMTP password and the DB password — leaked those in the view
    // (finding K-09). Endpoint `api_key`/`headers`/Gemini keys are masked too.
    view.ai.reasoning.keys = Vec::new();
    for key in view.ai.reasoning.clouds.gemini.keys.iter_mut() {
        key.key = mask_secret(&key.key);
    }
    view.ai.reasoning.clouds.openai_compat.api_key =
        mask_secret(&view.ai.reasoning.clouds.openai_compat.api_key);
    view.ai.reasoning.clouds.claude.api_key = mask_secret(&view.ai.reasoning.clouds.claude.api_key);
    for endpoint in view.ai.endpoints.values_mut() {
        *endpoint = engine::masked_endpoint(endpoint);
    }
    for key in view.gemini_keys.iter_mut() {
        key.key = mask_secret(&key.key);
    }
    view.log_ingestion.http.api_key = mask_secret(&view.log_ingestion.http.api_key);
    // WQ-11 T0.2: the additive per-source keys are secrets too.
    for key in view.log_ingestion.http.keys.iter_mut() {
        key.key = mask_secret(&key.key).into();
    }
    view.smtp.password = mask_secret(&view.smtp.password);
    view.db_password = mask_secret(&view.db_password);

    json_response(
        StatusCode::OK,
        &json!({
            "probe": probe,
            "summary": rec.summary,
            "fields": rec.fields,
            "config": view,
            "endpoints": endpoints,
            "agent_backends": agent_backends,
            "onboarding": onboarding,
            "migration": migration,
            "diagnostics": diagnostics,
        }),
    )
}

/// POST body (`applyBody` plus the WQ-8 patch sections).
#[derive(Debug, Default, Deserialize)]
struct ApplyBody {
    #[serde(default)]
    ai_mode: String,
    #[serde(default)]
    local_model: String,
    #[serde(default)]
    always_smallest_local: bool,
    #[serde(default)]
    use_cloud_when_no_gpu: Option<bool>,
    #[serde(default)]
    gemini_key: String,
    #[serde(default)]
    openai_key: String,
    #[serde(rename = "openai_base_url", default)]
    openai_base_url: String,
    #[serde(default)]
    claude_key: String,
    #[serde(default)]
    discovery_root: String,
    #[serde(default)]
    logs_root: String,
    #[serde(default)]
    use_ide_provided_models: Option<bool>,
    #[serde(default)]
    memory_projection_enabled: Option<bool>,
    #[serde(rename = "memory_git_store_personal_claims", default)]
    memory_git_store_personal_claims: String,
    // WQ-8 patch sections (contracts §5.1).
    #[serde(default)]
    endpoints: Option<engine::EndpointsPatch>,
    #[serde(default)]
    agent_backends: Option<engine::AgentBackendsPatch>,
    #[serde(default)]
    defaults: Option<engine::DefaultsPatch>,
    #[serde(default)]
    embedding: Option<engine::EmbeddingPatch>,
    /// Additive WQ-8 A3: the Gemini multi-key pool editor.
    #[serde(default)]
    gemini_keys: Option<engine::GeminiKeysPatch>,
    /// Full-list project editor (name/key/working repo path).
    #[serde(default)]
    projects: Option<engine::ProjectsPatch>,
}

impl ApplyBody {
    fn patch_present(&self) -> bool {
        self.endpoints.is_some()
            || self.agent_backends.is_some()
            || self.defaults.is_some()
            || self.embedding.is_some()
            || self.gemini_keys.is_some()
            || self.projects.is_some()
    }

    fn patch(&self) -> ApplyPatch {
        ApplyPatch {
            endpoints: self.endpoints.clone(),
            agent_backends: self.agent_backends.clone(),
            defaults: self.defaults.clone(),
            embedding: self.embedding.clone(),
            gemini_keys: self.gemini_keys.clone(),
            projects: self.projects.clone(),
        }
    }

    fn choices(&self, claims_mode: &str) -> crate::engine::UserChoices {
        crate::engine::UserChoices {
            ai_mode: self.ai_mode.clone(),
            local_model: self.local_model.clone(),
            always_smallest_local: self.always_smallest_local,
            use_cloud_when_no_gpu: self.use_cloud_when_no_gpu,
            gemini_key: self.gemini_key.clone(),
            openai_key: self.openai_key.clone(),
            openai_base_url: self.openai_base_url.clone(),
            claude_key: self.claude_key.clone(),
            discovery_root: self.discovery_root.clone(),
            logs_root: self.logs_root.clone(),
            use_ide_provided_models: self.use_ide_provided_models,
            memory_projection_enabled: self.memory_projection_enabled,
            memory_git_store_personal_claims: claims_mode.to_string(),
            ..Default::default()
        }
    }
}

/// POST /api/v1/settings (`handlePost).
async fn handle_post(st: &ApiState, req: Request) -> Response {
    let body: ApplyBody = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    // Validation : JSON 400 for the enum field.
    let claims_mode = body.memory_git_store_personal_claims.trim().to_lowercase();
    match claims_mode.as_str() {
        "" | "db_only" | "stub" | "in_repo" => {}
        _ => {
            return validation_response(vec![ValidationError {
                code: "invalid_claims_mode".to_string(),
                field: "memory_git_store_personal_claims".to_string(),
                message: "memory_git_store_personal_claims must be db_only, stub, or in_repo"
                    .to_string(),
                action: "Use db_only, stub, in_repo, or leave it empty for auto.".to_string(),
            }])
        }
    }

    let snapshot = st.cfg.read().expect("config lock").clone();
    let mut choices = body.choices(&claims_mode);
    let (out, diff) = if body.patch_present() {
        // Patch mode: the legacy AI fields (keys/ai_mode/local model) are
        // translated into the same patch; the non-AI fields apply directly.
        let mut base = engine::apply_runtime_choices(&snapshot, &choices);
        if let Some(value) = body.use_cloud_when_no_gpu {
            base.ai.reasoning.routing.use_cloud_when_no_gpu = value;
        }
        if let Some(value) = body.use_ide_provided_models {
            base.ai.reasoning.use_ide_provided_models = value;
        }
        if !body.local_model.trim().is_empty() && !body.local_model.eq_ignore_ascii_case("auto") {
            base.ai.reasoning.model = body.local_model.trim().to_string();
        }
        if body.always_smallest_local {
            base.ai.reasoning.always_smallest_local = true;
        }
        let mut patch = body.patch();
        let legacy = engine::patch_from_choices(&base, &choices);
        engine::merge_patches(&mut patch, legacy);
        match engine::apply_patch(&base, &patch) {
            Ok(applied) => applied,
            Err(errors) => return validation_response(errors),
        }
    } else {
        // Legacy path: preserve the pre-WQ-8 behavior exactly.
        choices.use_cloud_when_no_gpu = Some(body.use_cloud_when_no_gpu.unwrap_or(false));
        choices.use_ide_provided_models = Some(body.use_ide_provided_models.unwrap_or(false));
        choices.memory_projection_enabled = Some(body.memory_projection_enabled.unwrap_or(false));
        engine::apply(&snapshot, &choices)
    };

    let restart = engine::restart_required(&snapshot, &out);
    persist_and_reload(st, out, diff, restart).await
}

/// POST body for `/api/v1/settings/preset`.
#[derive(Debug, Default, Deserialize)]
struct PresetBody {
    #[serde(default)]
    preset: String,
    /// Optional embedding endpoint creation (the SPA's Ollama choice).
    #[serde(default)]
    endpoints: Option<engine::EndpointsPatch>,
    /// Optional embedding selection applied together with the preset.
    #[serde(default)]
    embedding: Option<engine::EmbeddingPatch>,
}

/// POST /api/v1/settings/preset — the SPA onboarding "Apply" (WQ-8 A1).
///
/// The preset mapping itself always comes from [`engine::preset_patch`], the
/// same single source of truth the CLI wizard uses. The optional `endpoints`
/// and `embedding` sections are explicit user choices and win over the preset's
/// own endpoint upsert. The response shape is identical to POST /settings.
async fn handle_preset(State(st): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let body: PresetBody = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let name = body.preset.trim();
    if name.is_empty() {
        return validation_response(vec![ValidationError {
            code: "invalid_preset".to_string(),
            field: "preset".to_string(),
            message: "the preset is required".to_string(),
            action: "Send {\"preset\": \"local-first\"} (local-first, free-first, subscription-first, byok or custom).".to_string(),
        }]);
    }
    let Some(preset) = engine::Preset::parse(name) else {
        return validation_response(vec![ValidationError {
            code: "invalid_preset".to_string(),
            field: "preset".to_string(),
            message: format!("unknown preset '{name}'"),
            action: "Use local-first, free-first, subscription-first, byok or custom.".to_string(),
        }]);
    };

    let snapshot = st.cfg.read().expect("config lock").clone();
    let probe = engine::probe(&snapshot.ai.embedding.url).await;
    // The explicit sections are the base: an embedding endpoint the user chose
    // wins over the preset's endpoint of the same name.
    let mut patch = engine::ApplyPatch {
        endpoints: body.endpoints,
        embedding: body.embedding,
        ..engine::ApplyPatch::default()
    };
    engine::merge_patches(&mut patch, engine::preset_patch(&snapshot, preset, &probe));
    let (out, diff) = match engine::apply_patch(&snapshot, &patch) {
        Ok(applied) => applied,
        Err(errors) => return validation_response(errors),
    };
    let restart = engine::restart_required(&snapshot, &out);
    persist_and_reload(&st, out, diff, restart).await
}

/// Writes the config, swaps the live snapshot, fires the sync hook and awaits
/// the hot-reload hook. A reload failure is an honest warning + restart.
async fn persist_and_reload(
    st: &ApiState,
    out: Config,
    diff: Vec<DiffEntry>,
    restart: bool,
) -> Response {
    let mut warnings = engine::diagnostics(&out);
    // `apply` clears the bookkeeping path on its copy; the on-disk target is
    // the live config's path (the legacy POST behavior).
    let mut path = st.cfg.read().expect("config lock").config_path.clone();
    if path.is_empty() {
        path = "config.json".to_string();
    }
    let data = match serde_json::to_string_pretty(&out) {
        Ok(data) => data,
        Err(err) => return plain_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    if let Some(parent) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent); // ignored here too
    }
    let written = match std::fs::write(&path, &data) {
        Ok(()) => path.clone(),
        // Scenario: fallback: write config.json into the process CWD
        Err(_) => match std::fs::write("config.json", &data) {
            Ok(()) => "config.json".to_string(),
            Err(err) => return plain_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        },
    };
    // Update the live shared config.
    {
        let mut live = st.cfg.write().expect("config lock");
        *live = out;
        live.config_path = written.clone();
    }
    // WQ-8 A11: a config change must be reflected by the next GET, so drop the
    // cached probe / loopback-scan results (the preset and migration paths
    // both land here too).
    engine::invalidate_detection_cache();
    // F0.6: the config changed — let the server lane re-evaluate the
    // config-gated tool surface.
    if let Some(on_change) = &st.on_change {
        on_change();
    }
    let mut restart_required = restart;
    if let Some(apply) = &st.apply {
        if let Err(err) = apply().await {
            warnings.push(format!(
                "The config was saved, but the live reload failed: {err}. Restart Ibis Assistant to apply it."
            ));
            restart_required = true;
        }
    }
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "path": written,
            "diff": diff,
            "restart_required": restart_required,
            "warnings": warnings,
        }),
    )
}

// ---------------------------------------------------------------------------
// WQ-8 actions
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct EndpointTestBody {
    #[serde(default)]
    name: String,
}

/// `POST /api/v1/settings/endpoints/test` `{name}`.
async fn handle_endpoint_test(State(st): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let body: EndpointTestBody = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return action_error(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "name",
            "the endpoint name is required",
            "Send {\"name\": \"<endpoint>\"}.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let Some(endpoint) = cfg.ai.endpoints.get(&name) else {
        return action_error(
            StatusCode::NOT_FOUND,
            "unknown_endpoint",
            "name",
            format!("endpoint '{name}' is not defined"),
            "Create the endpoint in Providers first.",
        );
    };
    let (ok, latency_ms, dimensions, diagnostic) = probe_endpoint(
        &cfg,
        &name,
        endpoint,
        cfg.ai.embedding.endpoint.trim() == name,
    )
    .await;
    json_response(
        StatusCode::OK,
        &json!({
            "ok": ok,
            "latency_ms": latency_ms,
            "dimensions": dimensions,
            "diagnostic": diagnostic,
        }),
    )
}

async fn probe_endpoint(
    cfg: &Config,
    name: &str,
    endpoint: &ibis_core::config::EndpointConfig,
    force_embed: bool,
) -> (bool, u64, Option<usize>, String) {
    let started = std::time::Instant::now();
    let Some(kind) = endpoint.kind() else {
        return (
            false,
            0,
            None,
            format!(
                "Endpoint '{name}' has unknown kind '{}'; set a valid kind.",
                endpoint.kind
            ),
        );
    };
    if kind.is_agent() {
        let registry = AgentRegistry::from_settings(&engine::agent_settings_map(&cfg.ai));
        let Some(backend) = registry.backend(endpoint.effective_backend()) else {
            return (
                false,
                started.elapsed().as_millis() as u64,
                None,
                format!(
                    "Agent backend '{}' is not available.",
                    endpoint.effective_backend()
                ),
            );
        };
        let detection = backend.detect().await;
        if !detection.found {
            return (
                false,
                started.elapsed().as_millis() as u64,
                None,
                format!(
                    "Binary '{}' was not found on PATH. {}",
                    backend.settings().binary,
                    detection.detail
                ),
            );
        }
        let health = backend.health().await;
        return (
            health.healthy,
            started.elapsed().as_millis() as u64,
            None,
            health.detail,
        );
    }
    let prefer_embed = force_embed
        || kind == EndpointKind::OpenAiEmbed
        || (kind.supports_embed() && endpoint.models.chat.trim().is_empty());
    let model = if prefer_embed {
        endpoint.models.embed.trim()
    } else {
        endpoint.models.chat.trim()
    };
    let model = if model.is_empty() {
        if endpoint.models.embed.trim().is_empty() {
            endpoint.models.chat.trim()
        } else {
            endpoint.models.embed.trim()
        }
    } else {
        model
    };
    let dimensions = if kind.supports_embed() && prefer_embed {
        Some(endpoint.effective_dimensions())
    } else {
        None
    };
    let Some(provider) = engine::http_endpoint_provider(name, endpoint, model, dimensions) else {
        return (
            false,
            started.elapsed().as_millis() as u64,
            None,
            format!("Endpoint '{name}' is not an HTTP endpoint with a base URL."),
        );
    };
    if !provider.is_functional().await {
        return (
            false,
            started.elapsed().as_millis() as u64,
            None,
            format!(
                "Endpoint '{name}' is not functional: set base_url, a model and a credential (api_key or api_key_env)."
            ),
        );
    }
    match provider.test().await {
        Ok(test) => (true, test.latency_ms, test.dimensions, test.detail),
        Err(err) => (
            false,
            started.elapsed().as_millis() as u64,
            None,
            format!("Endpoint '{name}' probe failed: {err}"),
        ),
    }
}

/// `POST /api/v1/settings/endpoints/models` `{name}`: best-effort model list
/// for the Providers model picker (OpenAI-compatible `/models`, Ollama
/// `/api/tags`, Gemini `/models`). An empty list + diagnostic degrades to the
/// free-text field.
async fn handle_endpoint_models(State(st): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let body: EndpointTestBody = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return action_error(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "name",
            "the endpoint name is required",
            "Send {\"name\": \"<endpoint>\"}.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let Some(endpoint) = cfg.ai.endpoints.get(&name) else {
        return action_error(
            StatusCode::NOT_FOUND,
            "unknown_endpoint",
            "name",
            format!("endpoint '{name}' is not defined"),
            "Create the endpoint in Providers first.",
        );
    };
    if endpoint.kind().is_some_and(|kind| kind.is_agent()) {
        let registry = st.registry(&cfg);
        let Some(backend) = registry.backend(endpoint.effective_backend()) else {
            return json_response(
                StatusCode::OK,
                &json!({"models": [], "diagnostic": "agent backend is not available"}),
            );
        };
        let detection = backend.detect().await;
        if !detection.found {
            return json_response(
                StatusCode::OK,
                &json!({"models": [], "diagnostic": detection.detail}),
            );
        }
        return match backend.models().await {
            Ok(models) => json_response(
                StatusCode::OK,
                &json!({
                    "models": models.into_iter().map(|model| model.id).collect::<Vec<_>>(),
                    "diagnostic": "",
                }),
            ),
            Err(err) => json_response(
                StatusCode::OK,
                &json!({"models": [], "diagnostic": err.to_string()}),
            ),
        };
    }
    let (models, diagnostic) = probe_models(endpoint).await;
    json_response(
        StatusCode::OK,
        &json!({"models": models, "diagnostic": diagnostic}),
    )
}

async fn probe_models(endpoint: &ibis_core::config::EndpointConfig) -> (Vec<String>, String) {
    let kind = endpoint.kind();
    let base = endpoint.base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return (Vec::new(), "base_url is empty".to_string());
    }
    let url = match kind {
        Some(EndpointKind::Ollama) => format!("{base}/api/tags"),
        _ => format!("{base}/models"),
    };
    let token = endpoint
        .resolve_api_key(&process_env_for_validation)
        .or_else(|| {
            endpoint
                .keys
                .iter()
                .map(|key| key.key.trim().to_string())
                .find(|key| !key.is_empty())
        })
        .unwrap_or_default();
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(client) => client,
        Err(err) => return (Vec::new(), err.to_string()),
    };
    let mut request = client.get(&url);
    if kind == Some(EndpointKind::AnthropicMessages) {
        request = request.header("anthropic-version", "2023-06-01");
    }
    if !token.is_empty() {
        match endpoint.effective_auth() {
            EndpointAuth::Bearer => {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            EndpointAuth::Header => {
                let name = endpoint.effective_auth_name().unwrap_or("x-api-key");
                request = request.header(name, token.clone());
            }
            EndpointAuth::Query => {
                let name = endpoint.effective_auth_name().unwrap_or("key");
                request = request.query(&[(name, token.as_str())]);
            }
            EndpointAuth::None => {}
        }
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(err) => {
            let text = if token.is_empty() {
                err.to_string()
            } else {
                err.to_string().replace(&token, "***")
            };
            return (Vec::new(), format!("model list request failed: {text}"));
        }
    };
    if !response.status().is_success() {
        return (
            Vec::new(),
            format!("model list request returned HTTP {}", response.status()),
        );
    }
    let value: serde_json::Value = match response.json().await {
        Ok(value) => value,
        Err(err) => {
            return (
                Vec::new(),
                format!("model list response is not JSON: {err}"),
            )
        }
    };
    let mut models = Vec::new();
    if let Some(data) = value.get("data").and_then(serde_json::Value::as_array) {
        for item in data {
            if let Some(id) = item.get("id").and_then(serde_json::Value::as_str) {
                models.push(id.to_string());
            }
        }
    }
    if let Some(items) = value.get("models").and_then(serde_json::Value::as_array) {
        for item in items {
            if let Some(id) = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(serde_json::Value::as_str)
            {
                models.push(id.to_string());
            }
        }
    }
    models.sort();
    models.dedup();
    let diagnostic = if models.is_empty() {
        "the endpoint returned no models; type the model name manually".to_string()
    } else {
        String::new()
    };
    (models, diagnostic)
}

/// `POST /api/v1/settings/migrate`: applies the in-memory legacy migration.
async fn handle_migrate(State(st): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let snapshot = st.cfg.read().expect("config lock").clone();
    let mut migrated = snapshot.clone();
    ibis_core::reasoning::normalize_ai_config(&mut migrated);
    if migrated == snapshot {
        return json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "path": snapshot.config_path,
                "diff": [],
                "restart_required": false,
                "warnings": ["Nothing to migrate: the config already uses ai.endpoints."],
            }),
        );
    }
    let env = |name: &str| process_env_for_validation(name);
    let errors: Vec<ValidationError> = ibis_core::config::validate_ai_config(&migrated.ai, &env)
        .into_iter()
        .map(ValidationError::from)
        .collect();
    if !errors.is_empty() {
        return validation_response(errors);
    }
    let diff = engine::config_diff(&snapshot, &migrated);
    persist_and_reload(&st, migrated, diff, false).await
}

fn process_env_for_validation(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[allow(clippy::result_large_err)]
fn agent_or_error(
    st: &ApiState,
    cfg: &Config,
    key: &str,
) -> Result<Arc<dyn ibis_agents::AgentBackend>, Response> {
    let registry = st.registry(cfg);
    registry.backend(key).ok_or_else(|| {
        action_error(
            StatusCode::NOT_FOUND,
            "unknown_agent_backend",
            "key",
            format!("agent backend '{key}' is not one of the six built-ins"),
            "Use one of: claude, codex, opencode, muse, antigravity, pi.",
        )
    })
}

#[allow(clippy::result_large_err)]
async fn require_binary(backend: &Arc<dyn ibis_agents::AgentBackend>) -> Result<(), Response> {
    let detection = backend.detect().await;
    if detection.found {
        return Ok(());
    }
    Err(action_error(
        StatusCode::CONFLICT,
        "binary_missing",
        "binary",
        format!(
            "the '{}' binary was not found on PATH",
            backend.settings().binary
        ),
        format!(
            "Install the vendor CLI or set ai.agent_backends.{}.binary to its full path. {}",
            backend.vendor().key(),
            detection.detail
        ),
    ))
}

fn agent_error_response(err: AgentError) -> Response {
    match err {
        AgentError::Unsupported(message) => action_error(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported",
            "",
            message,
            "This action is not available for this vendor.",
        ),
        AgentError::NotFound(message) => action_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "",
            message,
            "Start a new login flow or check the id.",
        ),
        AgentError::Auth(message) => action_error(
            StatusCode::UNAUTHORIZED,
            "auth_required",
            "",
            message,
            "Complete the vendor login flow and retry.",
        ),
        AgentError::Timeout(message) => action_error(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "",
            message,
            "Retry; check the vendor CLI/process health.",
        ),
        AgentError::Denied(message) => action_error(
            StatusCode::FORBIDDEN,
            "denied",
            "",
            message,
            "Adjust the permission policy in the Agents screen.",
        ),
        AgentError::Process(message) | AgentError::Protocol(message) | AgentError::Io(message) => {
            action_error(
                StatusCode::BAD_GATEWAY,
                "agent_error",
                "",
                message,
                "Check the vendor CLI and retry.",
            )
        }
    }
}

async fn handle_agent_detect(
    State(st): State<ApiState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let backend = match agent_or_error(&st, &cfg, &key) {
        Ok(backend) => backend,
        Err(response) => return response,
    };
    let detection: engine::DetectionView = backend.detect().await.into();
    json_response(StatusCode::OK, &detection)
}

async fn handle_agent_test(
    State(st): State<ApiState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let backend = match agent_or_error(&st, &cfg, &key) {
        Ok(backend) => backend,
        Err(response) => return response,
    };
    if let Err(response) = require_binary(&backend).await {
        return response;
    }
    let health: engine::HealthView = backend.health().await.into();
    json_response(StatusCode::OK, &health)
}

async fn handle_agent_models(
    State(st): State<ApiState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::GET && req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let backend = match agent_or_error(&st, &cfg, &key) {
        Ok(backend) => backend,
        Err(response) => return response,
    };
    if let Err(response) = require_binary(&backend).await {
        return response;
    }
    match backend.models().await {
        Ok(models) => {
            let models: Vec<engine::ModelInfoView> = models
                .into_iter()
                .map(engine::ModelInfoView::from)
                .collect();
            json_response(StatusCode::OK, &json!({"models": models}))
        }
        Err(err) => agent_error_response(err),
    }
}

async fn handle_agent_usage(
    State(st): State<ApiState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::GET {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let backend = match agent_or_error(&st, &cfg, &key) {
        Ok(backend) => backend,
        Err(response) => return response,
    };
    if let Err(response) = require_binary(&backend).await {
        return response;
    }
    match backend.usage().await {
        Ok(usage) => {
            let usage = usage.map(engine::UsageView::from);
            let diagnostic = if usage.is_none() {
                "The vendor CLI does not expose usage/quota for this backend.".to_string()
            } else {
                String::new()
            };
            json_response(
                StatusCode::OK,
                &json!({"usage": usage, "diagnostic": diagnostic}),
            )
        }
        Err(AgentError::Unsupported(message)) => json_response(
            StatusCode::OK,
            &json!({"usage": null, "diagnostic": message}),
        ),
        Err(err) => agent_error_response(err),
    }
}

async fn handle_login_start(
    State(st): State<ApiState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let backend = match agent_or_error(&st, &cfg, &key) {
        Ok(backend) => backend,
        Err(response) => return response,
    };
    if let Err(response) = require_binary(&backend).await {
        return response;
    }
    match backend.login_start().await {
        Ok(flow) => json_response(StatusCode::OK, &engine::LoginFlowView::from(flow)),
        Err(err) => agent_error_response(err),
    }
}

#[derive(Debug, Default, Deserialize)]
struct LoginCompleteBody {
    #[serde(default)]
    id: String,
    #[serde(default)]
    code: String,
}

async fn handle_login_status(
    State(st): State<ApiState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::GET {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let id = query_value(req.uri().query(), "id").unwrap_or_default();
    if id.trim().is_empty() {
        return action_error(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "id",
            "the login flow id is required",
            "Pass ?id=<flow id> from login/start.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let backend = match agent_or_error(&st, &cfg, &key) {
        Ok(backend) => backend,
        Err(response) => return response,
    };
    match backend.login_status(id.trim()).await {
        Ok(flow) => json_response(StatusCode::OK, &engine::LoginFlowView::from(flow)),
        Err(err) => agent_error_response(err),
    }
}

async fn handle_login_complete(
    State(st): State<ApiState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let body: LoginCompleteBody = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.id.trim().is_empty() {
        return action_error(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "id",
            "the login flow id is required",
            "Pass the id returned by login/start.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let backend = match agent_or_error(&st, &cfg, &key) {
        Ok(backend) => backend,
        Err(response) => return response,
    };
    match backend
        .login_complete(body.id.trim(), body.code.trim())
        .await
    {
        Ok(flow) => json_response(StatusCode::OK, &engine::LoginFlowView::from(flow)),
        Err(err) => agent_error_response(err),
    }
}

async fn handle_login_cancel(
    State(st): State<ApiState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "peer",
            "settings actions are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let body: LoginCompleteBody = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.id.trim().is_empty() {
        return action_error(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "id",
            "the login flow id is required",
            "Pass the id returned by login/start.",
        );
    }
    let cfg = st.cfg.read().expect("config lock").clone();
    let backend = match agent_or_error(&st, &cfg, &key) {
        Ok(backend) => backend,
        Err(response) => return response,
    };
    match backend.login_cancel(body.id.trim()).await {
        Ok(()) => json_response(StatusCode::OK, &json!({"ok": true})),
        Err(err) => agent_error_response(err),
    }
}

/// `splitFilter
pub(crate) fn split_filter(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

/// Minimal `net/url`-style query decoding:
/// `+` decodes to a space, `%XX` to the byte value.
pub(crate) fn query_value(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if percent_decode(k) == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// GET /api/v1/settings/approvals — the pending delegated-run requests.
/// Loopback-only: an approval must never arrive from (or be visible to) a
/// remote peer.
async fn handle_approvals_list(State(st): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "approvals",
            "approvals are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    match st.approvals {
        Some(approvals) => json_response(
            StatusCode::OK,
            &json!({
                "pending": approvals.pending(),
                "available": true,
                "loopback_only": true,
            }),
        ),
        None => json_response(
            StatusCode::OK,
            &json!({
                "pending": [],
                "available": false,
                "loopback_only": true,
                "note": "No delegated-run runtime is attached to this settings listener.",
            }),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct ApprovalRespondBody {
    task_id: String,
    request_id: String,
    allow: bool,
}

/// POST /api/v1/settings/approvals/respond `{task_id, request_id, allow}`.
async fn handle_approvals_respond(State(st): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    if !loopback_only(&req) {
        return action_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "approvals",
            "approvals are loopback-only",
            "Open the Settings UI on the local machine.",
        );
    }
    let Some(approvals) = st.approvals else {
        return action_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "approvals_unavailable",
            "approvals",
            "No delegated-run runtime is attached to this settings listener.",
            "Start the personal/server daemon, then retry from its Settings UI.",
        );
    };
    let body: ApprovalRespondBody = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.task_id.trim().is_empty() || body.request_id.trim().is_empty() {
        return action_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "task_id/request_id",
            "task_id and request_id are required",
            "Reload the Approvals screen and retry.",
        );
    }
    if approvals.respond(body.task_id.trim(), body.request_id.trim(), body.allow) {
        json_response(StatusCode::OK, &json!({ "ok": true }))
    } else {
        action_error(
            StatusCode::NOT_FOUND,
            "unknown_approval",
            "request_id",
            format!(
                "approval request `{}` for task `{}` is no longer pending",
                body.request_id, body.task_id
            ),
            "The request may have timed out or been answered already; refresh the list.",
        )
    }
}

/// GET /api/v1/settings/memory.
async fn handle_memory_list(state: State<ApiState>, req: Request) -> Response {
    memory_list(state, req, false).await
}

/// GET /api/v1/settings/memory/export.
async fn handle_memory_export(state: State<ApiState>, req: Request) -> Response {
    memory_list(state, req, true).await
}

/// Memory list/export body
async fn memory_list(State(st): State<ApiState>, req: Request, export: bool) -> Response {
    if req.method() != Method::GET {
        return method_not_allowed();
    }
    let unavailable = || {
        json_response(
            StatusCode::OK,
            &json!({
                "available": false,
                "memories": [],
                "message": "Memory database is not available.",
            }),
        )
    };
    let Some(memory) = st.memory.clone() else {
        return unavailable();
    };
    let mut limit = if export { 1000 } else { 100 };
    if let Some(requested) = query_value(req.uri().query(), "limit") {
        if let Ok(n) = requested.trim().parse::<i64>() {
            if n > 0 {
                limit = n as usize;
            }
        }
    }
    let params = MemoryListParams {
        project_name: query_value(req.uri().query(), "project_name").unwrap_or_default(),
        kinds: split_filter(&query_value(req.uri().query(), "kind").unwrap_or_default()),
        status: query_value(req.uri().query(), "status").unwrap_or_default(),
        visibility: query_value(req.uri().query(), "visibility").unwrap_or_default(),
        // C8 §4.10: store filter passthrough (`git|derived|all`, default all).
        store: query_value(req.uri().query(), "store").unwrap_or_default(),
        workstream: String::new(),
        // WQ-12 T1.3: default hides pending; `review=pending|all` widens.
        review: query_value(req.uri().query(), "review").unwrap_or_default(),
        limit,
        actor: String::new(),
        tiers: split_filter(&query_value(req.uri().query(), "tier").unwrap_or_default()),
        // WQ-13 B4: the HTTP browse surface keeps its pre-B4 arguments; the
        // scope filter is additive on the MCP memory tools only.
        scope: String::new(),
        include_archived: false,
    };
    let actor = actor_context(&req);
    match memory.list_memories(&actor, params).await {
        Err(MemoryApiError::DatabaseNotConnected) => unavailable(),
        Err(MemoryApiError::Other(err)) => {
            json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({"error": err}))
        }
        Ok(memories) => {
            if export {
                let mut resp = json_response(StatusCode::OK, &memories);
                resp.headers_mut().insert(
                    header::CONTENT_DISPOSITION,
                    header::HeaderValue::from_static("attachment; filename=\"ibis-memories.json\""),
                );
                resp
            } else {
                json_response(
                    StatusCode::OK,
                    &json!({
                        "available": true,
                        "memories": memories,
                    }),
                )
            }
        }
    }
}

/// POST body (`memoryShareBody).
#[derive(Debug, Default, Deserialize)]
struct MemoryShareBody {
    #[serde(default)]
    id: String,
    #[serde(default)]
    visibility: String,
}

/// POST /api/v1/settings/memory/share (`handleMemoryShare).
async fn handle_memory_share(State(st): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return method_not_allowed();
    }
    let actor = actor_context(&req);
    let Some(memory) = st.memory.clone() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"error": "memory database is not available"}),
        );
    };
    let bytes = match axum::body::to_bytes(req.into_body(), MAX_APPLY_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(err) => return plain_error(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    let mut body: MemoryShareBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"error": "invalid JSON body"}),
            )
        }
    };
    body.id = body.id.trim().to_string();
    body.visibility = body.visibility.trim().to_lowercase();
    if body.id.is_empty() || (body.visibility != "personal" && body.visibility != "team") {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error": "id and visibility (personal or team) are required"}),
        );
    }
    let result = if body.visibility == "team" {
        memory.memory_share(&actor, &body.id, &[]).await
    } else {
        memory
            .memory_update(
                &actor,
                MemoryUpdateParams {
                    id: body.id.clone(),
                    visibility: Some("personal".to_string()),
                    ..Default::default()
                },
            )
            .await
    };
    match result {
        Err(err) => json_response(StatusCode::CONFLICT, &json!({"error": err.to_string()})),
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({"ok": true, "visibility": body.visibility}),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: splitFilter semantics.
    #[test]
    fn split_filter_trims_and_drops_empty() {
        assert_eq!(
            split_filter(" rule , decision ,,  "),
            vec!["rule", "decision"]
        );
        assert!(split_filter("").is_empty());
    }

    /// Query decoding parity with net/url (percent + plus).
    #[test]
    fn query_value_decodes() {
        assert_eq!(
            query_value(Some("kind=working_state&visibility=team"), "visibility"),
            Some("team".to_string())
        );
        assert_eq!(
            query_value(Some("a=b%20c&x=%2B"), "a"),
            Some("b c".to_string())
        );
        assert_eq!(query_value(Some("x=%2B"), "x"), Some("+".to_string()));
        assert_eq!(query_value(Some("kind=rule"), "missing"), None);
    }

    /// Scenario: OpenURL.
    #[test]
    fn open_url_trims_slashes() {
        assert_eq!(
            open_url("http://127.0.0.1:3030"),
            "http://127.0.0.1:3030/settings/"
        );
        assert_eq!(
            open_url("http://127.0.0.1:3030/"),
            "http://127.0.0.1:3030/settings/"
        );
    }
}
