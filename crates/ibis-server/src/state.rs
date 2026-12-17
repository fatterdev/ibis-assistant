//! Shared server state and service assembly — the server prologue
//! (config → logger →
//! discovery → embedded DB → AI providers → ticketing/repopr/search wiring
//! → background workers).
//!
//! D8 (degraded mode): the SurrealDB executor is a first-class
//! `Option<Arc<dyn Executor>>`; a failed connect leaves the server running
//! clone-only. The plugin stdio binding swaps the DB (and rebuilds the
//! search service) lazily on workspace bind — mutated a shared `*Config`
//! and a captured-by-value interface from a goroutine without a lock
//! (N-A01/N-A11); the Rust state machine swaps `Arc` snapshots
//! behind locks instead.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use ibis_ai::{
    AIProvider, AuthMode, ClaudeProvider, Client, CloudPool, CostHint, CursorLMProvider,
    FallbackChain, GeminiProvider, HttpDialectKind, HttpEndpointAuth, HttpEndpointConfig,
    HttpEndpointProvider, McpSamplingProvider, OllamaChatProvider, OllamaProvider,
    OpenAICompatProvider, ReasoningRouter, RouterConfig, SamplingTransport,
};
use ibis_core::config::{
    Config, EndpointAuth, EndpointConfig, EndpointCost, EndpointKind, GeminiKeyConfig,
};
use ibis_db::executor::{Executor, Vars};
use ibis_db::process::ProcessManager;
use ibis_db::value::SurrealValue;
use ibis_ingest_dynamic::queue::ProjectIngestionManager;
use ibis_repopr::service::Service as RepoprService;
use ibis_search::search::SearchService;
use ibis_ticketing::service::Service as TicketingService;

// WQ-9 P3 item 3: config watcher / `memory.dynamics` hot reload. Declared here
// (with an explicit path) because the module belongs to the server-state
// surface while the task's file ownership keeps `lib.rs` untouched; it is
// reachable as `ibis_server::state::config_watch`.
#[path = "config_watch.rs"]
pub mod config_watch;

/// Bridges the orchestrating [`Client`] into the [`AIProvider`] surface the
/// search service and optimizer consume ( passed `*ai.Client` where an
/// `AIProvider` was expected via method-set compatibility; Rust needs an
/// explicit adapter).
pub struct ClientAIAdapter(pub Arc<Client>);

#[async_trait::async_trait]
impl AIProvider for ClientAIAdapter {
    fn name(&self) -> &str {
        "ibis-ai-client"
    }

    /// WQ-15: the adapter is role-ambiguous; expose the real backend for each
    /// role so the live topology can attribute AI calls per provider/model.
    fn embedding_identity(&self) -> Option<(&str, &str)> {
        self.0.embedding_identity()
    }

    fn reasoning_identity(&self) -> Option<(&str, &str)> {
        self.0.reasoning_identity()
    }

    /// WQ-8 R1: the adapter is role-ambiguous (`cost_hint` stays `None`), so
    /// call sites ask for the role they are about to bill.
    fn embedding_cost_hint(&self) -> Option<CostHint> {
        self.0.embedding_cost_hint()
    }

    fn reasoning_cost_hint(&self) -> Option<CostHint> {
        self.0.reasoning_cost_hint()
    }

    async fn is_functional(&self) -> bool {
        self.0.is_functional()
    }

    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, ibis_ai::AiError> {
        self.0.embed_text(text).await
    }

    /// Forward the batch call too. Without this override the trait default
    /// returns `unsupported`, so the ingest BatchManager stores code chunks
    /// without vectors even when the client's embedding provider is healthy
    /// (F7: `batch_embed_text is not supported by provider 'ibis-ai-client'`).
    async fn batch_embed_text(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ibis_ai::AiError> {
        self.0.batch_embed_text(texts).await
    }

    async fn generate_content(
        &self,
        contents: &[ibis_ai::Content],
        config: ibis_ai::GenerationConfig,
    ) -> Result<ibis_ai::Candidate, ibis_ai::AiError> {
        self.0.generate_content(contents, config).await
    }

    async fn stop(&self) {
        self.0.stop().await;
    }
}

/// One `init_project`-style session record.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepoSession {
    pub project_name: String,
    pub origin_url: String,
    pub branch: String,
    pub commit: String,
}

/// The services shared by every tool handler.
pub struct AppState {
    /// Live config — the single canonical store, shared with the settings
    /// API router (the original mutated one `*cfg`; this crate keeps one
    /// `Arc<RwLock<Config>>` so the plugin binding and `settings_apply`
    /// swaps are visible everywhere without the original race, N-A01).
    pub cfg: Arc<RwLock<Config>>,
    /// D8 degraded-mode state machine: `None` = clone-only. Shared cell so
    /// the ingestion closure sees the plugin late binding too.
    pub db: Arc<RwLock<Option<Arc<dyn Executor>>>>,
    /// Search service; rebuilt when the DB binds (plugin late binding).
    pub search: Arc<RwLock<Arc<SearchService>>>,
    /// WQ-8 hot reload (contracts §5.3): the AI stack is a swappable cell like
    /// `search`. Readers take a cheap snapshot with [`AppState::ai`].
    pub ai: Arc<RwLock<Arc<Client>>>,
    pub ticket: Arc<TicketingService>,
    pub repopr: Arc<RepoprService>,
    /// init_project / update_project_status / repo_pr session map.
    pub sessions: Mutex<HashMap<String, RepoSession>>,
    /// WQ-13 B1: assigned repo ids keyed by display name, label, sighting key,
    /// remote, folder basename and local declaration (all lowercased).
    /// Populated by [`crate::repo_identity::resolve_repo_identities`] after the
    /// DB binds; a miss falls back to the sighting key for clone-only boots.
    pub repo_ids: Arc<RwLock<HashMap<String, String>>>,
    /// Fire-and-forget ingestion queue (`update_project_status`).
    pub ingestion: Arc<ProjectIngestionManager>,
    /// Discovered + configured repository roots (background indexing targets).
    pub active_repos: Vec<String>,
    /// The embedded SurrealDB process handle (stopped on shutdown).
    pub db_process: Mutex<Option<ProcessManager>>,
    /// F0.4 live-update registry: `resources/subscribe` /
    /// `subscriptions/listen` subscribers notified with
    /// `notifications/resources/updated` on memory mutations.
    pub resource_subs: crate::resources::ResourceSubscriptions,
    /// F0.5 MCP sampling: the session-peer registry feeding the
    /// `mcp_sampling` reasoning provider (tool dispatch attaches the peer).
    pub sampling: Arc<crate::sampling::SamplingSessionRegistry>,
    /// E16 — durable task runner (absent until a DB is connected).
    pub tasks: Mutex<Option<Arc<crate::tasks::TaskRunner>>>,
    /// E16 — token shared by runners created at boot and on late DB binding.
    pub task_shutdown: tokio_util::sync::CancellationToken,
    /// F0.6 dynamic tool discovery: the session-peer broadcast set for
    /// `notifications/tools/list_changed` (initialized sessions) plus the
    /// ticketing visibility the tool list last carried.
    pub tool_discovery: crate::tool_discovery::ToolDiscovery,
}

impl AppState {
    /// Current config snapshot (cheap deep clone; the settings router holds
    /// the same lock).
    pub fn config(&self) -> Arc<Config> {
        Arc::new(self.cfg.read().unwrap().clone())
    }

    /// Resolved memory-dynamics settings (`memory.dynamics`, WQ-9 T0.2).
    ///
    /// Reads the snapshot installed by [`AppState::rebuild_search`] (cheap
    /// clone, no config re-resolution).
    pub fn dynamics(&self) -> ibis_search::memory::dynamics::DynamicsSettings {
        self.search().dynamics.clone()
    }

    /// F0.6 dynamic tool discovery gate: `true` when at least one ticketing
    /// provider is registered — the condition under which the `ticket_*`
    /// group is announced on `tools/list`.
    pub fn ticketing_configured(&self) -> bool {
        !self.ticket.capabilities().providers.is_empty()
    }

    /// F0.6: re-checks the config-gated tool visibility and, when it flipped,
    /// announces `notifications/tools/list_changed` to every initialized
    /// session. Called after config swaps (the `settings_apply` tool and the
    /// settings HTTP API; both hot-reload the ticketing service first).
    pub async fn refresh_tool_visibility(&self) {
        self.tool_discovery
            .publish_ticketing_visibility(self.ticketing_configured())
            .await;
    }

    /// Current DB snapshot (D8).
    pub fn db(&self) -> Option<Arc<dyn Executor>> {
        self.db.read().unwrap().clone()
    }

    /// Current search service snapshot.
    pub fn search(&self) -> Arc<SearchService> {
        self.search.read().unwrap().clone()
    }

    /// Current AI client snapshot (hot-reloadable; contracts §5.3). The
    /// returned `Arc` keeps the provider stack alive for the caller's lifetime
    /// even if a settings apply swaps the cell meanwhile.
    pub fn ai(&self) -> Arc<Client> {
        self.ai.read().unwrap().clone()
    }

    /// E16 — current task runner, if a DB is connected.
    pub fn tasks(&self) -> Option<Arc<crate::tasks::TaskRunner>> {
        self.tasks.lock().unwrap().clone()
    }

    /// Swaps the DB and rebuilds the search service over it (plugin late
    /// binding). Returns whether a DB was already bound.
    ///
    /// Requires a Tokio runtime: the store's lifetime embedding dimension is
    /// read on a background task and published to the (already running)
    /// ephemeral settings server (WQ-8 A9).
    pub async fn bind_db(self: &Arc<Self>, db: Arc<dyn Executor>) -> bool {
        let replaced = {
            let mut guard = self.db.write().unwrap();
            let replaced = guard.is_some();
            *guard = Some(db.clone());
            replaced
        };
        self.rebuild_search();
        // WQ-13 B1: the plugin late binding is a boot too - resolve the
        // assigned repo ids before the first write reaches the store.
        crate::repo_identity::resolve_repo_identities(self).await;
        // E16: a plugin/stdio runtime binds its DB after construction; the
        // task runner must exist for that DB too.
        let dimension_db = db.clone();
        {
            let mut slot = self.tasks.lock().unwrap();
            if slot.is_none() {
                let cfg = self.config();
                let policy = ibis_optimization::tasks::TaskPolicy::new(
                    cfg.tasks.lease_secs,
                    cfg.tasks.heartbeat_secs,
                    cfg.tasks.max_recoveries,
                    cfg.tasks.retention_days,
                );
                *slot = Some(Arc::new(crate::tasks::TaskRunner::new(
                    Arc::new(crate::tasks::DbTaskStore::new(db)),
                    policy,
                    self.task_shutdown.child_token(),
                )));
            }
        }
        // WQ-8 A9: the plugin settings server is created before the workspace
        // (and therefore the DB) binds, so its Embeddings screen starts with
        // "store dimension unknown". Read the authoritative dimension and
        // refresh the live server; no listener → the call is a no-op. The
        // handle is detached on purpose: binding must not wait on the read.
        let _refresh = tokio::spawn(async move {
            match ibis_db::schema::read_store_dimension(dimension_db.as_ref()).await {
                Ok(dimension) => {
                    ibis_settings::refresh_ephemeral_store_dimension(dimension).await;
                }
                Err(err) => tracing::warn!(
                    "Could not read the store embedding dimension for the settings view: {err}"
                ),
            }
        });
        replaced
    }

    /// Rebuilds the search service against the current DB/AI snapshot,
    /// installing the git-bound claim plumbing and the runtime policy in one
    /// pass ( ; the plugin late binding rebuild lands here too
    /// — N-A11).
    pub fn rebuild_search(&self) {
        let db = self.db();
        let adapter: Arc<dyn AIProvider> = Arc::new(ClientAIAdapter(self.ai()));
        let ai: Option<Arc<dyn AIProvider>> = Some(Arc::new(ibis_ai::MeteredProvider::new(
            adapter,
            ibis_ai::Metrics::global().clone(),
        )));
        let mut service = SearchService::new(db, ai);
        let runner = ibis_git::GitRunner::anonymous();
        service.git_anchors = Some(Arc::new(ibis_git::GitAnchorRunner::new(runner.clone())));
        service.claim_writer = Some(Arc::new(ibis_git::GitCommitter::new(runner.clone())));
        service.notes = Some(Arc::new(ibis_git::GitNotesRunner::new(runner)));
        let cfg = self.config();
        service.personal_claims_policy =
            ibis_search::memory::claim_store::resolve_personal_claims_policy(
                &cfg.memory.git_store.personal_claims,
                &cfg.runtime_mode,
            );
        service.hot_ref_cache_disabled = cfg.world_state.code_cache_disabled;
        service.fusion_mode = ibis_search::retrieval_boost::FusionMode::resolve(&cfg.search.fusion);
        service.candidate_window =
            (cfg.search.candidates as usize).max(ibis_search::search::VECTOR_CHANNEL_LIMIT);
        service.query_expansion =
            ibis_search::retrieval_boost::QueryExpansionMode::resolve(&cfg.search.query_expansion);
        service.rerank_mode = ibis_search::rerank::RerankMode::resolve(&cfg.search.rerank);
        service.schema_enforcement = ibis_search::memory::details::SchemaEnforcement::resolve(
            &cfg.memory.schema_enforcement,
        );
        service.observations = ibis_search::memory::observations::ObservationSettings::from_config(
            &cfg.ai.observations,
        );
        service.agentic = ibis_search::agentic::AgenticSettings::from_config(&cfg.search.agentic);
        service.dynamics =
            ibis_search::memory::dynamics::DynamicsSettings::from_config(&cfg.memory.dynamics);
        service.capture =
            ibis_search::memory::capture_policy::CapturePolicy::from_config(&cfg.memory.capture);
        // WQ-14 T1.4/T1.5: the session-start health block follows the same
        // kill switch as the collector, its notify toggle and the advice mode
        // (`mode=off` means no advice, so no health block).
        service.health_enabled = cfg.health.enabled;
        service.health_session_start = cfg.health.enabled
            && cfg.health.notify.session_start
            && cfg.health.advice.resolved_mode().0 != ibis_core::health::HealthAdviceMode::Off;
        service.buffer = Arc::new(ibis_search::memory::dynamics::AccessAndSynapseBuffer::new(
            service.dynamics.buffer.flush_entries,
        ));
        *self.search.write().unwrap() = Arc::new(service);
    }

    /// Rebuilds the AI stack from the live config and swaps it in (WQ-8
    /// contracts §5.3).
    ///
    /// Search is rebuilt because it holds a [`ClientAIAdapter`] snapshot;
    /// background workers that captured the boot snapshot keep it until their
    /// next restart (documented residual). The previous client is intentionally
    /// not stopped: it may share the Ollama process handle with the new one and
    /// in-flight calls still hold `Arc` snapshots.
    pub async fn rebuild_ai(&self) -> Result<(), String> {
        let cfg = self.config();
        let db = self.db();
        let assembly = assemble_ai(&cfg, db, false, self.sampling.clone()).await;
        let client = assembly.client;
        let descriptors = ai_descriptors(&cfg);
        let reasoning = descriptors
            .iter()
            .find(|descriptor| descriptor.role == "reasoning")
            .map(|descriptor| descriptor.name.as_str())
            .unwrap_or("none");
        let embedding = descriptors
            .iter()
            .find(|descriptor| descriptor.role == "embedding")
            .map(|descriptor| descriptor.name.as_str())
            .unwrap_or("none");
        *self.ai.write().unwrap() = client;
        self.rebuild_search();
        tracing::info!(
            "ai.reloaded endpoints={} reasoning={} embedding={}",
            cfg.ai.endpoints.len(),
            reasoning,
            embedding
        );
        Ok(())
    }

    /// Sets a project session (`setSession; empty names are ignored).
    pub fn set_session(&self, session: RepoSession) {
        if session.project_name.trim().is_empty() {
            return;
        }
        self.sessions
            .lock()
            .unwrap()
            .insert(session.project_name.clone(), session);
    }

    /// Reads a project session.
    pub fn get_session(&self, project_name: &str) -> Option<RepoSession> {
        self.sessions.lock().unwrap().get(project_name).cloned()
    }

    /// WQ-13 B1: maps a display name (or a key) to the **assigned**
    /// `repo:<ulid>` when the store resolver has run. A miss keeps the
    /// WQ-10 sighting key (clone-only boots and pre-binding reads).
    pub fn project_key(&self, project: &str) -> String {
        let key = project.trim().to_lowercase();
        if !key.is_empty() {
            if let Some(id) = self.repo_ids.read().unwrap().get(&key) {
                return id.clone();
            }
        }
        self.config().project_key(project)
    }

    /// `resolveMemoryWriteProject : the explicit name
    /// wins; otherwise the single configured/discovered candidate resolves.
    pub fn resolve_memory_write_project(&self, explicit: &str) -> Result<String, String> {
        let cfg = self.config();
        let name = explicit.trim();
        if !name.is_empty() {
            // WQ-13 B1: a display name resolves to the assigned repo id when
            // the store resolver has run; unknown names keep the sighting key.
            return Ok(self.project_key(name));
        }
        let mut candidates: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut add = |name: &str| {
            let name = name.trim();
            if name.is_empty() {
                return;
            }
            let key = name.to_lowercase();
            if seen.insert(key) {
                candidates.push(name.to_string());
            }
        };
        for p in &cfg.projects {
            // WQ-10 T2.3: the default project argument is the resolved key
            // when one exists, so every write lands on the shared identity.
            let key = p.key.trim();
            if !key.is_empty() {
                add(key);
            } else if !p.name.trim().is_empty() {
                add(&p.name);
            } else if !p.working_repo_path.trim().is_empty() {
                add(&basename_of(p.working_repo_path.trim()));
            }
        }
        for root in &self.active_repos {
            add(&basename_of(root.trim()));
        }
        for name in self.sessions.lock().unwrap().keys() {
            add(name);
        }
        if candidates.len() == 1 {
            let candidate = candidates.remove(0);
            return Ok(self.project_key(&candidate));
        }
        Err("project_name is required".to_string())
    }

    /// Workspace-aware variant used by harness hooks (WQ-12 capture): an
    /// explicit project name still wins; otherwise the repo root carried by the
    /// transcript resolves against the configured `working_repo_path` entries.
    /// The single-candidate fallback stays as the last resort, so a hook in a
    /// one-project setup keeps working without any extra argument.
    pub fn resolve_memory_write_project_for_workspace(
        &self,
        explicit: &str,
        workspace: &str,
    ) -> Result<String, String> {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            return self.resolve_memory_write_project(explicit);
        }
        let workspace = workspace.trim();
        if !workspace.is_empty() {
            let cfg = self.config();
            if let Some(name) = project_for_workspace(&cfg.projects, workspace) {
                return Ok(self.project_key(&name));
            }
            for root in &self.active_repos {
                if same_path(root, workspace) {
                    return Ok(self.project_key(&basename_of(root)));
                }
            }
        }
        self.resolve_memory_write_project(explicit)
    }

    /// `resolveMemoryProjectionRoot
    pub fn resolve_memory_projection_root(&self, project_name: &str) -> String {
        let want = project_name.trim();
        let cfg = self.config();
        for p in &cfg.projects {
            let root = p.working_repo_path.trim();
            if root.is_empty() {
                continue;
            }
            let base = basename_of(root);
            if want.is_empty()
                || p.name.eq_ignore_ascii_case(want)
                || p.key.eq_ignore_ascii_case(want)
                || base.eq_ignore_ascii_case(want)
            {
                return root.to_string();
            }
        }
        for root in &self.active_repos {
            let root = root.trim();
            if root.is_empty() {
                continue;
            }
            let base = basename_of(root);
            if want.is_empty() || base.eq_ignore_ascii_case(want) {
                return root.to_string();
            }
        }
        for root in &cfg.git_repos {
            let root = root.trim();
            if root.is_empty() {
                continue;
            }
            let base = basename_of(root);
            if want.is_empty() || base.eq_ignore_ascii_case(want) {
                return root.to_string();
            }
        }
        String::new()
    }

    /// Optional `.ibis/memory` projection after memory writes (
    /// `maybeProjectMemory`).
    pub async fn maybe_project_memory(&self, project_name: &str) {
        let cfg = self.config();
        if !cfg.memory.projection_enabled {
            return;
        }
        let root = self.resolve_memory_projection_root(project_name);
        if root.is_empty() {
            return;
        }
        let mut name = project_name.trim().to_string();
        if name.is_empty() {
            name = basename_of(&root);
        }
        let service = self.search();
        if let Err(e) =
            ibis_search::memory::projection::write_memory_projection(&service, &root, &name).await
        {
            tracing::warn!("memory projection failed: {e}");
        }
    }
}

/// Basename of a path as an owned String (module-level fn: inline closures
/// over `&OsStr` are inferred at a concrete lifetime inside Send futures —
/// rustc limitation).
pub(crate) fn basename_of(path: &str) -> String {
    match std::path::Path::new(path).file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => String::new(),
    }
}

/// True when two paths point at the same directory. Canonicalization wins; a
/// path that does not exist yet still compares after separator/case
/// normalization so a configured-but-not-cloned repo resolves.
fn same_path(a: &str, b: &str) -> bool {
    fn normalize(path: &str) -> String {
        let trimmed = path.trim();
        let canonical =
            std::fs::canonicalize(trimmed).unwrap_or_else(|_| std::path::PathBuf::from(trimmed));
        let text = canonical
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    }
    !a.trim().is_empty() && !b.trim().is_empty() && normalize(a) == normalize(b)
}

/// Maps a repo root to the configured project identity (key first, then
/// display name, then folder name).
fn project_for_workspace(
    projects: &[ibis_core::config::ProjectConfig],
    workspace: &str,
) -> Option<String> {
    projects.iter().find_map(|project| {
        let root = project.working_repo_path.trim();
        if root.is_empty() || !same_path(root, workspace) {
            return None;
        }
        if !project.key.trim().is_empty() {
            return Some(project.key.trim().to_string());
        }
        if !project.name.trim().is_empty() {
            return Some(project.name.trim().to_string());
        }
        Some(basename_of(root))
    })
}

/// The assembled AI stack (`assemble_ai` result).
pub struct AiAssembly {
    pub client: Arc<Client>,
}

/// One provider the assembly would build, described without touching the
/// network. WQ-8 contracts §2.8: legacy→endpoint equivalence tests compare
/// these descriptors instead of live providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiProviderDescriptor {
    /// `embedding`, `reasoning` or `cloud`.
    pub role: &'static str,
    pub name: String,
    pub model: String,
    pub base_url: String,
    pub kind: String,
}

fn descriptor(
    role: &'static str,
    name: impl Into<String>,
    model: impl Into<String>,
    base_url: impl Into<String>,
    kind: impl Into<String>,
) -> AiProviderDescriptor {
    AiProviderDescriptor {
        role,
        name: name.into(),
        model: model.into(),
        base_url: base_url.into(),
        kind: kind.into(),
    }
}

/// Environment lookup used by endpoint credential resolution (file > env).
fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn http_dialect_kind(kind: EndpointKind) -> Option<HttpDialectKind> {
    match kind {
        EndpointKind::OpenAiChat => Some(HttpDialectKind::OpenAiChat),
        EndpointKind::OpenAiEmbed => Some(HttpDialectKind::OpenAiEmbed),
        EndpointKind::AnthropicMessages => Some(HttpDialectKind::AnthropicMessages),
        EndpointKind::Gemini => Some(HttpDialectKind::Gemini),
        EndpointKind::Ollama => Some(HttpDialectKind::Ollama),
        _ => None,
    }
}

fn auth_mode(auth: EndpointAuth) -> AuthMode {
    match auth {
        EndpointAuth::None => AuthMode::None,
        EndpointAuth::Bearer => AuthMode::Bearer,
        EndpointAuth::Header => AuthMode::Header,
        EndpointAuth::Query => AuthMode::Query,
    }
}

/// Resolved endpoint auth (contracts §2.2/§3.3): kind default, file > env,
/// and `anthropic_messages` pinned to `x-api-key` unless auth is explicitly
/// disabled.
fn endpoint_http_auth(endpoint: &EndpointConfig) -> HttpEndpointAuth {
    let mut mode = auth_mode(endpoint.effective_auth());
    if endpoint.kind() == Some(EndpointKind::AnthropicMessages) && mode != AuthMode::None {
        mode = AuthMode::Header;
    }
    let token = if mode == AuthMode::None {
        String::new()
    } else {
        let env = |name: &str| env_value(name);
        endpoint.resolve_api_key(&env).unwrap_or_default()
    };
    let name = match mode {
        AuthMode::Header | AuthMode::Query => endpoint
            .effective_auth_name()
            .unwrap_or_default()
            .to_string(),
        AuthMode::None | AuthMode::Bearer => String::new(),
    };
    HttpEndpointAuth { mode, token, name }
}

fn endpoint_headers(endpoint: &EndpointConfig) -> Vec<(String, String)> {
    endpoint
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.get().clone()))
        .collect()
}

/// Effective embedding model (contracts §2.3): `ai.embedding.model` wins,
/// else the endpoint's `models.embed`.
fn embedding_model<'a>(cfg: &'a Config, endpoint: &'a EndpointConfig) -> &'a str {
    let configured = cfg.ai.embedding.model.trim();
    if configured.is_empty() {
        endpoint.models.embed.trim()
    } else {
        configured
    }
}

fn endpoint_http_config(
    name: &str,
    endpoint: &EndpointConfig,
    model: &str,
) -> Option<HttpEndpointConfig> {
    let kind = http_dialect_kind(endpoint.kind()?)?;
    let base_url = endpoint.base_url.trim();
    if base_url.is_empty() {
        return None;
    }
    Some(HttpEndpointConfig {
        name: name.to_string(),
        kind,
        base_url: base_url.to_string(),
        auth: endpoint_http_auth(endpoint),
        headers: endpoint_headers(endpoint),
        model: model.to_string(),
        timeout: std::time::Duration::from_secs(120),
        extra_body: serde_json::Map::new(),
    })
}

/// WQ-8 R1: pricing hint for one endpoint (contracts §2.2/§10).
///
/// - `cost = free|subscription` -> [`CostHint::FREE`] ($0 API cost; tokens are
///   still counted for quota/observability);
/// - `cost = paid` with any configured price -> the configured USD/MTok
///   (a missing side is $0, never a silent blend);
/// - `cost = paid` without prices -> `None`, which keeps the historical
///   blended $0.15/1M rate.
fn endpoint_cost_hint(endpoint: &EndpointConfig) -> Option<CostHint> {
    match endpoint.effective_cost() {
        EndpointCost::Free | EndpointCost::Subscription => Some(CostHint::FREE),
        EndpointCost::Paid => match (endpoint.usd_per_mtok_in, endpoint.usd_per_mtok_out) {
            (None, None) => None,
            (input, output) => Some(CostHint::new(input.unwrap_or(0.0), output.unwrap_or(0.0))),
        },
    }
}

fn http_endpoint_provider(
    name: &str,
    endpoint: &EndpointConfig,
    model: &str,
    dimensions: Option<usize>,
) -> Option<HttpEndpointProvider> {
    let cfg = endpoint_http_config(name, endpoint, model)?;
    let provider = HttpEndpointProvider::new(cfg).with_cost_hint(endpoint_cost_hint(endpoint));
    Some(match dimensions {
        Some(dimensions) => provider.with_dimensions(Some(dimensions)),
        None => provider,
    })
}

fn gemini_base_url(endpoint: &EndpointConfig) -> &str {
    let configured = endpoint.base_url.trim();
    if configured.is_empty() {
        ibis_ai::DEFAULT_GEMINI_BASE_URL
    } else {
        configured
    }
}

/// True when `model` is a Gemini embedding model id (`models/gemini-embedding-001`,
/// `text-embedding-004`, ...). The multi-key pool is Gemini-specific, while the
/// legacy `ai.embedding.model` default (`nomic-embed-text`) belongs to Ollama
/// and must not leak into the Gemini wire path.
fn is_gemini_embedding_model(model: &str) -> bool {
    let bare = model.trim().trim_start_matches("models/");
    bare.starts_with("gemini-embedding")
        || bare.starts_with("text-embedding")
        || bare.starts_with("embedding-")
}

/// Embedding model for the Gemini multi-key pool: `ai.embedding.model` when it
/// is a Gemini embedding model, else the endpoint's own `models.embed` when
/// that one is, else `None` (the pool keeps its pinned default). The endpoint
/// declaration is consulted second so the legacy Ollama default does not mask
/// an explicitly configured Gemini endpoint model.
fn gemini_pool_embed_model(cfg: &Config, endpoint: &EndpointConfig) -> Option<String> {
    let configured = cfg.ai.embedding.model.trim();
    if is_gemini_embedding_model(configured) {
        return Some(configured.to_string());
    }
    let declared = endpoint.models.embed.trim();
    if is_gemini_embedding_model(declared) {
        return Some(declared.to_string());
    }
    None
}

/// Converts the on-disk Gemini key rows into the provider's runtime form,
/// filling the default RPM exactly like the legacy path.
fn gemini_keys_from_config(keys: &[GeminiKeyConfig], default_rpm: i64) -> Vec<ibis_ai::KeyConfig> {
    keys.iter()
        .map(|key| {
            let mut rpm = key.rpm;
            if rpm <= 0 {
                rpm = default_rpm;
            }
            ibis_ai::KeyConfig {
                key: key.key.clone(),
                rpm,
                tpm: key.tpm,
                rpd: key.rpd,
                owner: key.owner.clone(),
                allow_overage: key.allow_overage,
                ..Default::default()
            }
        })
        .collect()
}

/// Gemini keys for an endpoint: its own pool first, then the legacy
/// `clouds.gemini.keys` (contracts §2.7).
fn endpoint_gemini_keys(cfg: &Config, endpoint: &EndpointConfig) -> Vec<ibis_ai::KeyConfig> {
    if !endpoint.keys.is_empty() {
        gemini_keys_from_config(&endpoint.keys, cfg.gemini_default_rpm)
    } else {
        effective_gemini_keys(cfg)
    }
}

/// Effective reasoning provider: an exact endpoint name wins over a built-in
/// with the same spelling (contracts §2.4); the plugin default maps
/// `hybrid`/empty to `ide_sampling`.
fn effective_reasoning_provider(cfg: &Config) -> String {
    let raw = cfg.ai.reasoning.provider.trim();
    if cfg.ai.endpoints.contains_key(raw) {
        return raw.to_string();
    }
    let lowered = raw.to_lowercase();
    if (lowered.is_empty() || lowered == "hybrid")
        && ibis_core::config::is_plugin_runtime(&cfg.runtime_mode)
    {
        "ide_sampling".to_string()
    } else {
        lowered
    }
}

fn effective_fallback_order(cfg: &Config) -> Vec<String> {
    let mut order = cfg.ai.reasoning.routing.cloud_fallback_order.clone();
    if order.is_empty() {
        order = vec!["gemini", "openai_compat", "claude"]
            .into_iter()
            .map(String::from)
            .collect();
    }
    order
}

fn endpoint_chat_descriptor(
    role: &'static str,
    name: &str,
    endpoint: &EndpointConfig,
) -> Option<AiProviderDescriptor> {
    let kind = endpoint.kind()?;
    if kind.is_agent() {
        // Agent reasoning is wired through `ibis-agents`; the descriptor keeps
        // the endpoint visible to diagnostics/equivalence tests even though the
        // provider is not an HTTP dialect.
        return Some(descriptor(
            role,
            name,
            endpoint.models.chat.clone(),
            String::new(),
            kind.as_str(),
        ));
    }
    if !kind.supports_chat() {
        return None;
    }
    Some(descriptor(
        role,
        name,
        endpoint.models.chat.clone(),
        endpoint.base_url.clone(),
        kind.as_str(),
    ))
}

/// Legacy cloud provider descriptor (no endpoint): same model/base URL/kind
/// the pre-registry assembly used.
fn legacy_cloud_descriptor(cfg: &Config, name: &str) -> Option<AiProviderDescriptor> {
    match name {
        "gemini" if cfg.ai.reasoning.cloud_has_credentials("gemini") => Some(descriptor(
            "cloud",
            "gemini",
            cfg.ai.reasoning.model.clone(),
            ibis_core::reasoning::LEGACY_GEMINI_BASE_URL,
            "gemini",
        )),
        "openai_compat"
            if !cfg
                .ai
                .reasoning
                .clouds
                .openai_compat
                .api_key
                .trim()
                .is_empty() =>
        {
            Some(descriptor(
                "cloud",
                "openai_compat",
                cfg.ai.reasoning.clouds.openai_compat.model.clone(),
                cfg.ai.reasoning.clouds.openai_compat.base_url.clone(),
                "openai_chat",
            ))
        }
        "claude" if !cfg.ai.reasoning.clouds.claude.api_key.trim().is_empty() => Some(descriptor(
            "cloud",
            "claude",
            cfg.ai.reasoning.clouds.claude.model.clone(),
            ibis_core::reasoning::LEGACY_ANTHROPIC_BASE_URL,
            "anthropic_messages",
        )),
        _ => None,
    }
}

fn legacy_embedding_descriptor(cfg: &Config) -> AiProviderDescriptor {
    match cfg.ai.embedding.provider.as_str() {
        "gemini" => descriptor(
            "embedding",
            "gemini",
            cfg.ai.embedding.model.clone(),
            ibis_core::reasoning::LEGACY_GEMINI_BASE_URL,
            "gemini",
        ),
        // `ollama` and unknown providers both fall back to Ollama.
        _ => descriptor(
            "embedding",
            "ollama",
            cfg.ai.embedding.model.clone(),
            cfg.ai.embedding.url.clone(),
            "ollama",
        ),
    }
}

fn embedding_descriptor(cfg: &Config) -> Option<AiProviderDescriptor> {
    let name = cfg.ai.embedding.endpoint.trim();
    if !name.is_empty() {
        if let Some(endpoint) = cfg.ai.endpoints.get(name) {
            if endpoint.supports_embed() {
                return Some(descriptor(
                    "embedding",
                    name,
                    embedding_model(cfg, endpoint),
                    endpoint.base_url.clone(),
                    endpoint.kind().map(|kind| kind.as_str()).unwrap_or(""),
                ));
            }
        }
        // WQ-8: an explicitly selected embedding endpoint never falls back to
        // the legacy provider — mixing models/dimensions is a silent
        // correctness bug. The diagnostic explains how to fix it.
        return None;
    }
    Some(legacy_embedding_descriptor(cfg))
}

fn reasoning_descriptor(cfg: &Config, provider: &str) -> Option<AiProviderDescriptor> {
    if let Some(endpoint) = cfg.ai.endpoints.get(provider) {
        return endpoint_chat_descriptor("reasoning", provider, endpoint);
    }
    match provider {
        "gemini" | "openai_compat" | "claude" => {
            legacy_cloud_descriptor(cfg, provider).map(|mut descriptor| {
                descriptor.role = "reasoning";
                descriptor
            })
        }
        "cursor" => Some(descriptor(
            "reasoning",
            "cursor",
            cfg.ai.reasoning.model.clone(),
            "",
            "cursor_lm",
        )),
        "ollama" => Some(descriptor(
            "reasoning",
            "ollama",
            cfg.ai.reasoning.model.clone(),
            cfg.ai.embedding.url.clone(),
            "ollama",
        )),
        "hybrid" | "" => Some(descriptor(
            "reasoning",
            "hybrid",
            cfg.ai.reasoning.model.clone(),
            "",
            "router",
        )),
        "ide_sampling" | "mcp_sampling" => Some(descriptor(
            "reasoning",
            "ide_sampling",
            cfg.ai.reasoning.model.clone(),
            "",
            "mcp_sampling",
        )),
        _ => None,
    }
}

fn cloud_descriptor(cfg: &Config, name: &str) -> Option<AiProviderDescriptor> {
    if let Some(endpoint) = cfg.ai.endpoints.get(name) {
        return endpoint_chat_descriptor("cloud", name, endpoint);
    }
    if name == "cursor"
        && (cfg.ai.reasoning.use_ide_provided_models
            || cfg.ai.reasoning.provider.eq_ignore_ascii_case("cursor"))
    {
        return Some(descriptor(
            "cloud",
            "cursor",
            cfg.ai.reasoning.model.clone(),
            "",
            "cursor_lm",
        ));
    }
    legacy_cloud_descriptor(cfg, name).map(|mut descriptor| {
        descriptor.role = "cloud";
        descriptor
    })
}

/// Pure description of the providers [`assemble_ai`] would build. Used by the
/// legacy→endpoint equivalence tests (contracts §2.8) and by `rebuild_ai` for
/// the reload log; never touches the network.
pub fn ai_descriptors(cfg: &Config) -> Vec<AiProviderDescriptor> {
    let mut out = Vec::new();
    if let Some(embedding) = embedding_descriptor(cfg) {
        out.push(embedding);
    }
    let provider = effective_reasoning_provider(cfg);
    if let Some(descriptor) = reasoning_descriptor(cfg, &provider) {
        out.push(descriptor);
    }
    for name in effective_fallback_order(cfg) {
        if let Some(descriptor) = cloud_descriptor(cfg, &name) {
            if !out.iter().any(|existing| {
                existing.role == descriptor.role && existing.name == descriptor.name
            }) {
                out.push(descriptor);
            }
        }
    }
    out
}

/// Actionable assembly diagnostics: unknown endpoints, capabilities that
/// cannot serve the requested role and unknown fallback entries. The
/// assembly logs these; the settings diagnostics surface can reuse them.
pub fn ai_diagnostics(cfg: &Config) -> Vec<String> {
    let mut out = Vec::new();

    let embedding_endpoint = cfg.ai.embedding.endpoint.trim();
    if !embedding_endpoint.is_empty() {
        match cfg.ai.endpoints.get(embedding_endpoint) {
            None => out.push(format!(
                "ai.embedding.endpoint '{embedding_endpoint}' is not defined in ai.endpoints; embeddings are disabled. Add the endpoint or clear ai.embedding.endpoint."
            )),
            Some(endpoint) => match endpoint.kind() {
                None => out.push(format!(
                    "embedding endpoint '{embedding_endpoint}' has unknown kind '{}'; embeddings are disabled. Set a valid kind or clear ai.embedding.endpoint.",
                    endpoint.kind
                )),
                Some(kind) if kind.is_agent() => out.push(format!(
                    "embedding endpoint '{embedding_endpoint}' kind '{}' is an agent backend and cannot produce embeddings; embeddings are disabled. Use openai_embed, gemini or ollama, or clear ai.embedding.endpoint.",
                    kind.as_str()
                )),
                Some(kind) if !kind.supports_embed() => out.push(format!(
                    "embedding endpoint '{embedding_endpoint}' kind '{}' cannot produce embeddings; embeddings are disabled. Use openai_embed, gemini or ollama, or clear ai.embedding.endpoint.",
                    kind.as_str()
                )),
                _ => {
                    if embedding_model(cfg, endpoint).trim().is_empty() {
                        out.push(format!(
                            "embedding endpoint '{embedding_endpoint}' has no model; set ai.embedding.model or the endpoint's models.embed."
                        ));
                    }
                    if let Some(dimensions) = endpoint
                        .dimensions
                        .filter(|dimensions| *dimensions != cfg.ai.embedding.dimensions)
                    {
                        out.push(format!(
                            "embedding endpoint '{embedding_endpoint}' declares {dimensions} dimensions but ai.embedding.dimensions is {}; align them (lifetime choice: re-embed or restore the previous dimension).",
                            cfg.ai.embedding.dimensions
                        ));
                    }
                }
            },
        }
    }

    let provider = effective_reasoning_provider(cfg);
    if let Some(endpoint) = cfg.ai.endpoints.get(&provider) {
        match endpoint.kind() {
            None => out.push(format!(
                "reasoning endpoint '{provider}' has unknown kind '{}'; reasoning is disabled",
                endpoint.kind
            )),
            Some(kind) if kind.is_agent() => {
                if let Some(message) = agent_reasoning_diagnostic(cfg, &provider, endpoint) {
                    out.push(message);
                }
            }
            Some(kind) if !kind.supports_chat() => out.push(format!(
                "reasoning endpoint '{provider}' kind '{}' cannot generate chat completions; reasoning is disabled",
                kind.as_str()
            )),
            _ => {}
        }
    } else if !provider.is_empty()
        && !ibis_core::config::REASONING_BUILTIN_PROVIDERS.contains(&provider.as_str())
    {
        out.push(format!(
            "reasoning provider '{provider}' is neither a built-in nor a configured endpoint; reasoning is disabled"
        ));
    }

    for name in effective_fallback_order(cfg) {
        if let Some(endpoint) = cfg.ai.endpoints.get(&name) {
            if endpoint.kind().is_some_and(|kind| !kind.supports_chat()) {
                out.push(format!(
                    "ai.reasoning.routing.cloud_fallback_order entry '{name}' cannot generate chat completions; it is skipped"
                ));
            }
            continue;
        }
        if ibis_core::config::legacy_endpoint_kind(&name).is_some() {
            continue;
        }
        if name == "cursor" && cfg.ai.reasoning.use_ide_provided_models {
            continue;
        }
        out.push(format!(
            "ai.reasoning.routing.cloud_fallback_order entry '{name}' is neither an endpoint nor a legacy cloud; it is skipped"
        ));
    }

    out
}

/// S5: why an agent-kind reasoning endpoint is not wired (`None` when it is).
fn agent_reasoning_diagnostic(
    cfg: &Config,
    endpoint_name: &str,
    endpoint: &EndpointConfig,
) -> Option<String> {
    let backend_key = endpoint.effective_backend();
    let effective = cfg.ai.effective_agent_backends();
    let Some(backend) = effective.get(backend_key) else {
        return Some(format!(
            "reasoning endpoint '{endpoint_name}' references unknown agent backend '{backend_key}'; reasoning is disabled"
        ));
    };
    if !backend.enabled {
        return Some(format!(
            "reasoning endpoint '{endpoint_name}' uses agent backend '{backend_key}', which is disabled in ai.agent_backends; reasoning is off"
        ));
    }
    let Some(vendor) = ibis_agents::AgentVendor::all()
        .into_iter()
        .find(|vendor| vendor.key() == backend_key)
    else {
        return Some(format!(
            "reasoning endpoint '{endpoint_name}' references unknown agent backend '{backend_key}'; reasoning is disabled"
        ));
    };
    if let Err(error) = ibis_agents::reasoning_support(vendor) {
        return Some(format!(
            "reasoning endpoint '{endpoint_name}' is excluded from reasoning: {error}"
        ));
    }
    if endpoint.models.chat.trim().is_empty() {
        return Some(format!(
            "reasoning endpoint '{endpoint_name}' has no models.chat; reasoning is off"
        ));
    }
    None
}

/// Builds the Ollama embedding provider, attaching the persistent L2 cache
/// when `ai.embedding.disk_cache` is on and a DB executor exists (B6). The
/// dimension comes from `ai.embedding.dimensions` (WQ-8 D6) — the same value
/// the DiskANN indexes pin. Boot-time prune drops rows older than the TTL.
async fn ollama_provider_with_disk_cache(
    cfg: &Config,
    db: Option<Arc<dyn Executor>>,
    model: &str,
    url: &str,
) -> OllamaProvider {
    let provider = OllamaProvider::new(model, url);
    if !cfg.ai.embedding.disk_cache {
        return provider;
    }
    let Some(exec) = db else {
        tracing::info!("Embedding disk_cache on but no DB executor; L2 cache disabled");
        return provider;
    };
    let dim = cfg.ai.embedding.dimensions;
    let store = Arc::new(crate::assembly::DbEmbeddingCacheStore::new(
        exec,
        model.to_string(),
        dim,
    )) as Arc<dyn ibis_ai::EmbeddingCacheStore>;
    let ttl = cfg.ai.embedding.disk_cache_ttl_secs;
    let pruned = store.prune(ttl).await;
    tracing::info!(
        "Embedding disk cache: L2 enabled (model {model}, dim {dim}); boot prune dropped {pruned} rows older than {ttl}s"
    );
    provider.with_disk_cache(store, dim)
}

/// D12: wraps the assembled reasoning stack in the exact-match response
/// cache when `ai.response_cache.enabled` is on and a DB executor exists.
/// The wrapper is inert for calls that do not carry a `ResponseCacheSpec`
/// (ask/agentic), and a missing DB or a failing store degrades to the live
/// provider. Boot-time prune drops rows older than the configured TTL.
async fn reasoning_with_response_cache(
    cfg: &Config,
    db: Option<Arc<dyn Executor>>,
    reasoning: Option<Arc<dyn AIProvider>>,
) -> Option<Arc<dyn AIProvider>> {
    if !cfg.ai.response_cache.enabled {
        return reasoning;
    }
    let reasoning = reasoning?;
    let Some(exec) = db else {
        tracing::info!("Response cache on but no DB executor; L2 cache disabled");
        return Some(reasoning);
    };
    let store = Arc::new(crate::assembly::DbResponseCacheStore::new(exec));
    let ttl = cfg.ai.response_cache.ttl_secs;
    let pruned = ibis_ai::ResponseCacheStore::prune(store.as_ref(), ttl).await;
    tracing::info!(
        "Response cache: L2 enabled (exact-match tier); boot prune dropped {pruned} rows older than {ttl}s"
    );
    let store: Arc<dyn ibis_ai::ResponseCacheStore> = store;
    Some(Arc::new(ibis_ai::CachedGenerate::new(reasoning, store)) as Arc<dyn AIProvider>)
}

/// Legacy embedding switch (unchanged behavior): `ai.embedding.endpoint`
/// empty, or the endpoint cannot serve embeddings.
async fn legacy_embedding_provider(
    cfg: &Config,
    db: Option<Arc<dyn Executor>>,
    plugin_unbound: bool,
    usage_store: Option<Arc<dyn ibis_ai::UsageStore>>,
    runner: &mut Option<Arc<ibis_ai::OllamaProcess>>,
) -> Option<Arc<dyn AIProvider>> {
    match cfg.ai.embedding.provider.as_str() {
        "ollama" => {
            if !plugin_unbound {
                match ibis_ai::ensure_ollama(
                    &cfg.ai.embedding.url,
                    &cfg.ai.embedding.model,
                    cfg.ai.embedding.auto_start,
                    cfg.ai.embedding.auto_update,
                )
                .await
                {
                    Ok(outcome) => {
                        if let Some(process) = outcome.process {
                            *runner = Some(Arc::new(process));
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Ollama initialization failed/skipped: {e}. Embedding provider might be non-functional."
                        )
                    }
                }
            }
            Some(Arc::new(
                ollama_provider_with_disk_cache(
                    cfg,
                    db,
                    &cfg.ai.embedding.model,
                    &cfg.ai.embedding.url,
                )
                .await,
            ) as Arc<dyn AIProvider>)
        }
        "gemini" => Some(Arc::new(GeminiProvider::new_with_embed_options(
            effective_gemini_keys(cfg),
            usage_store,
            ibis_ai::DEFAULT_GEMINI_BASE_URL,
            // WQ-8 R2: honor the configured dimension on the legacy path too
            // (the legacy 768 default omits `outputDimensionality`).
            ibis_ai::gemini::EmbedPoolOptions {
                model: None,
                dimensions: Some(cfg.ai.embedding.dimensions),
            },
        )) as Arc<dyn AIProvider>),
        other => {
            tracing::warn!("Unknown embedding provider: {other}. Defaulting to Ollama.");
            Some(Arc::new(
                ollama_provider_with_disk_cache(
                    cfg,
                    db,
                    &cfg.ai.embedding.model,
                    &cfg.ai.embedding.url,
                )
                .await,
            ) as Arc<dyn AIProvider>)
        }
    }
}

/// True when `url` targets this machine (`localhost`, `127.0.0.1`, `::1`),
/// with or without a scheme and port. Only a loopback Ollama endpoint may be
/// auto-started (WQ-8 A10): starting a local daemon can never serve a remote
/// endpoint URL.
fn is_loopback_url(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return false;
    }
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else if host_port.parse::<std::net::IpAddr>().is_ok() {
        // Bare IPv6 literal (`::1`): splitting on ':' would truncate it.
        host_port
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    ibis_core::config::is_loopback_host(host)
}

/// WQ-8 A10: the endpoint-Ollama auto-start decision. Pure so it is unit
/// tested without spawning a daemon: never in a plugin-unbound runtime, only
/// when auto-start is enabled, and only for a loopback endpoint URL.
fn endpoint_ollama_should_autostart(
    plugin_unbound: bool,
    auto_start: bool,
    base_url: &str,
) -> bool {
    !plugin_unbound && auto_start && is_loopback_url(base_url)
}

/// Embedding through a named endpoint (contracts §2.3/D6). Returns `None`
/// when the endpoint cannot serve embeddings; the caller falls back to the
/// legacy path (the actionable diagnostic is emitted by [`ai_diagnostics`]).
///
/// The `is_functional` checks below are pure credential/URL checks (no
/// network), so they need no caching (WQ-8 A11).
async fn endpoint_embedding_provider(
    cfg: &Config,
    db: Option<Arc<dyn Executor>>,
    name: &str,
    endpoint: &EndpointConfig,
    usage_store: Option<Arc<dyn ibis_ai::UsageStore>>,
    plugin_unbound: bool,
    runner: &mut Option<Arc<ibis_ai::OllamaProcess>>,
) -> Option<Arc<dyn AIProvider>> {
    let kind = endpoint.kind()?;
    if kind.is_agent() || !kind.supports_embed() {
        return None;
    }
    let model = embedding_model(cfg, endpoint).to_string();
    match kind {
        EndpointKind::Ollama => {
            // WQ-8 A10: the legacy path auto-starts a local Ollama before
            // building the provider; the endpoint path used to skip it. Do it
            // here too — but only for a loopback endpoint: a remote URL must
            // never start a daemon on this machine. `EndpointConfig` has no
            // per-endpoint `auto_start`, so `ai.embedding.auto_start` stays the
            // single switch (documented in the A9–A11 evidence doc).
            if endpoint_ollama_should_autostart(
                plugin_unbound,
                cfg.ai.embedding.auto_start,
                &endpoint.base_url,
            ) {
                match ibis_ai::ensure_ollama(
                    endpoint.base_url.trim(),
                    &model,
                    cfg.ai.embedding.auto_start,
                    cfg.ai.embedding.auto_update,
                )
                .await
                {
                    Ok(outcome) => {
                        if let Some(process) = outcome.process {
                            *runner = Some(Arc::new(process));
                        }
                    }
                    Err(e) => tracing::warn!(
                        "Ollama initialization failed/skipped for embedding endpoint '{name}': {e}. Embedding provider might be non-functional."
                    ),
                }
            }
            // A local Ollama is free; explicit endpoint prices override it.
            let hint = endpoint_cost_hint(endpoint).or(Some(CostHint::FREE));
            Some(Arc::new(
                ollama_provider_with_disk_cache(cfg, db, &model, endpoint.base_url.trim())
                    .await
                    .with_cost_hint(hint),
            ) as Arc<dyn AIProvider>)
        }
        EndpointKind::Gemini => {
            let keys = endpoint_gemini_keys(cfg, endpoint);
            if !keys.is_empty() {
                // The multi-key pool is pinned to a Gemini embedding model;
                // the legacy `ai.embedding.model` default is an Ollama model,
                // so only a Gemini model id overrides the pin.
                let pool_model = gemini_pool_embed_model(cfg, endpoint);
                if pool_model.is_none() && !model.trim().is_empty() {
                    tracing::warn!(
                        "Embedding endpoint '{name}' uses the Gemini multi-key pool, which is pinned to '{}'; the configured model '{model}' is not a Gemini embedding model and is ignored",
                        ibis_ai::gemini::EMBEDDING_MODEL
                    );
                }
                // WQ-8 R2: honor the configured dimension on the wire
                // (`outputDimensionality`); the legacy 768 default omits it.
                let options = ibis_ai::gemini::EmbedPoolOptions {
                    model: pool_model,
                    dimensions: Some(cfg.ai.embedding.dimensions),
                };
                return Some(Arc::new(
                    GeminiProvider::new_with_embed_options(
                        keys,
                        usage_store,
                        gemini_base_url(endpoint),
                        options,
                    )
                    .with_cost_hint(endpoint_cost_hint(endpoint)),
                ) as Arc<dyn AIProvider>);
            }
            let provider =
                http_endpoint_provider(name, endpoint, &model, Some(cfg.ai.embedding.dimensions))?;
            if !provider.is_functional().await {
                tracing::warn!(
                    "Embedding endpoint '{name}' is not functional (missing credential or URL); embeddings are disabled. Fix the endpoint or clear ai.embedding.endpoint"
                );
                return None;
            }
            Some(Arc::new(provider) as Arc<dyn AIProvider>)
        }
        EndpointKind::OpenAiEmbed => {
            let provider =
                http_endpoint_provider(name, endpoint, &model, Some(cfg.ai.embedding.dimensions))?;
            if !provider.is_functional().await {
                tracing::warn!(
                    "Embedding endpoint '{name}' is not functional (missing credential or URL); embeddings are disabled. Fix the endpoint or clear ai.embedding.endpoint"
                );
                return None;
            }
            Some(Arc::new(provider) as Arc<dyn AIProvider>)
        }
        _ => None,
    }
}

/// Reasoning through an agent backend (contracts §4.4/S5). The provider is a
/// single-turn, text-only `AIProvider` with a deny-all/read-only profile; the
/// vendor adapters enforce the policy and hard-fail if a tool executes.
fn agent_reasoning_provider(
    cfg: &Config,
    name: &str,
    endpoint: &EndpointConfig,
) -> Option<Arc<dyn AIProvider>> {
    let backend_key = endpoint.effective_backend();
    let settings = ibis_settings::agent_settings_map(&cfg.ai);
    let registry = ibis_agents::AgentRegistry::from_settings(&settings);
    let backend = match registry.backend(backend_key) {
        Some(backend) => backend,
        None => {
            tracing::warn!(
                endpoint = %name,
                backend = %backend_key,
                "agent endpoint references an unknown backend; reasoning is off"
            );
            return None;
        }
    };
    if let Err(error) = ibis_agents::reasoning_support(backend.vendor()) {
        tracing::warn!(
            endpoint = %name,
            backend = %backend_key,
            %error,
            "agent endpoint is excluded from reasoning (still available for delegation/onboarding)"
        );
        return None;
    }
    if !backend.settings().enabled {
        tracing::warn!(
            endpoint = %name,
            backend = %backend_key,
            "agent endpoint is disabled in ai.agent_backends; reasoning is off"
        );
        return None;
    }
    let model = endpoint.models.chat.trim();
    if model.is_empty() {
        tracing::warn!(
            endpoint = %name,
            backend = %backend_key,
            "agent endpoint has no models.chat; reasoning is off"
        );
        return None;
    }
    let profile = ibis_agents::ReasoningProfile::from_permission(
        backend.vendor(),
        String::new(),
        backend.settings().permissions.reasoning,
    );
    let timeout = std::time::Duration::from_secs(backend.settings().limits.timeout_secs.max(1));
    tracing::info!(
        endpoint = %name,
        backend = %backend_key,
        model,
        vendor = %backend.vendor().key(),
        "agent reasoning endpoint enabled (single turn, tools denied)"
    );
    // WQ-8 R1: agent backends bill through a vendor subscription/free tier;
    // only explicit endpoint prices replace the $0 default.
    let hint = endpoint_cost_hint(endpoint).or(Some(CostHint::FREE));
    Some(Arc::new(
        ibis_agents::AgentReasoningProvider::new(backend, model, profile, timeout)
            .with_cost_hint(hint),
    ) as Arc<dyn AIProvider>)
}

/// Reasoning through a named endpoint (contracts §2.4). Agent kinds go
/// through the `ibis-agents` S5 adapter; HTTP kinds use the dialect layer.
async fn endpoint_reasoning_provider(
    cfg: &Config,
    name: &str,
    endpoint: &EndpointConfig,
    usage_store: Option<Arc<dyn ibis_ai::UsageStore>>,
) -> Option<Arc<dyn AIProvider>> {
    let kind = endpoint.kind()?;
    if kind.is_agent() {
        return agent_reasoning_provider(cfg, name, endpoint);
    }
    if !kind.supports_chat() {
        return None;
    }
    let model = endpoint.models.chat.trim();
    match kind {
        EndpointKind::Ollama => {
            // A local Ollama is free; explicit endpoint prices override it.
            let hint = endpoint_cost_hint(endpoint).or(Some(CostHint::FREE));
            Some(Arc::new(
                OllamaChatProvider::new(model, endpoint.base_url.trim()).with_cost_hint(hint),
            ) as Arc<dyn AIProvider>)
        }
        EndpointKind::Gemini => {
            let keys = endpoint_gemini_keys(cfg, endpoint);
            if !keys.is_empty() {
                return Some(Arc::new(
                    GeminiProvider::new_with_base_url(keys, usage_store, gemini_base_url(endpoint))
                        .with_cost_hint(endpoint_cost_hint(endpoint)),
                ) as Arc<dyn AIProvider>);
            }
            let provider = http_endpoint_provider(name, endpoint, model, None)?;
            if !provider.is_functional().await {
                tracing::warn!(
                    "Reasoning endpoint '{name}' is not functional (missing credential or URL)"
                );
                return None;
            }
            Some(Arc::new(provider) as Arc<dyn AIProvider>)
        }
        _ => {
            let provider = http_endpoint_provider(name, endpoint, model, None)?;
            if !provider.is_functional().await {
                tracing::warn!(
                    "Reasoning endpoint '{name}' is not functional (missing credential or URL)"
                );
                return None;
            }
            Some(Arc::new(provider) as Arc<dyn AIProvider>)
        }
    }
}

/// One cloud-pool member: a named endpoint when present, else the legacy
/// cloud of the same name (contracts §2.4/§2.7).
async fn named_cloud_provider(
    cfg: &Config,
    name: &str,
    usage_store: Option<Arc<dyn ibis_ai::UsageStore>>,
) -> Option<Arc<dyn AIProvider>> {
    if let Some(endpoint) = cfg.ai.endpoints.get(name) {
        return endpoint_reasoning_provider(cfg, name, endpoint, usage_store).await;
    }
    match name {
        "gemini" if cfg.ai.reasoning.cloud_has_credentials("gemini") => Some(Arc::new(
            GeminiProvider::new(effective_gemini_keys(cfg), usage_store),
        )
            as Arc<dyn AIProvider>),
        "openai_compat"
            if !cfg
                .ai
                .reasoning
                .clouds
                .openai_compat
                .api_key
                .trim()
                .is_empty() =>
        {
            let cloud = &cfg.ai.reasoning.clouds.openai_compat;
            Some(Arc::new(OpenAICompatProvider::new(
                &cloud.base_url,
                &cloud.api_key,
                &cloud.model,
            )) as Arc<dyn AIProvider>)
        }
        "claude" if !cfg.ai.reasoning.clouds.claude.api_key.trim().is_empty() => {
            let cloud = &cfg.ai.reasoning.clouds.claude;
            Some(Arc::new(ClaudeProvider::new(&cloud.api_key, &cloud.model)) as Arc<dyn AIProvider>)
        }
        _ => None,
    }
}

/// Registers one provider for both direct selection and the cloud pool.
fn remember_provider(
    direct_pick: &mut HashMap<String, Arc<dyn AIProvider>>,
    cloud_providers: &mut HashMap<String, Arc<dyn AIProvider>>,
    name: &str,
    provider: Arc<dyn AIProvider>,
) {
    direct_pick.insert(name.to_string(), provider.clone());
    cloud_providers.insert(name.to_string(), provider);
}

/// Builds the AI client from config (parity with the original provider switches).
/// `sampling` is the F0.5 MCP-sampling seam (`SamplingSessionRegistry`): the
/// `ide_sampling`/`mcp_sampling` reasoning provider sends
/// `sampling/createMessage` through it, with the lm-bridge and local Ollama
/// steps of the chain as fallbacks.
pub async fn assemble_ai(
    cfg: &Config,
    db: Option<Arc<dyn Executor>>,
    plugin_unbound: bool,
    sampling: Arc<dyn SamplingTransport>,
) -> AiAssembly {
    let probe = ibis_settings::probe(&cfg.ai.embedding.url).await;
    let local_model = ibis_settings::resolve_local_model(&cfg.ai.reasoning, &probe);
    tracing::info!(
        "AI probe: tier={} vram_mib={} cpu_only={} ollama={} recommended_local={}",
        probe.tier.as_str(),
        probe.vram_mib,
        probe.cpu_only,
        probe.ollama_reachable,
        local_model
    );

    for warning in ai_diagnostics(cfg) {
        tracing::warn!("{warning}");
    }

    // 6a. Embedding provider: the registry wins when `ai.embedding.endpoint`
    // is set; otherwise (or when the endpoint cannot serve embeddings) the
    // legacy provider switch below is unchanged.
    let mut runner: Option<Arc<ibis_ai::OllamaProcess>> = None;
    let usage_store: Option<Arc<dyn ibis_ai::UsageStore>> = db
        .clone()
        .map(|exec| Arc::new(DbUsageStore(exec)) as Arc<dyn ibis_ai::UsageStore>);
    let embedding_endpoint = cfg.ai.embedding.endpoint.trim();
    let embedding: Option<Arc<dyn AIProvider>> = if embedding_endpoint.is_empty() {
        legacy_embedding_provider(
            cfg,
            db.clone(),
            plugin_unbound,
            usage_store.clone(),
            &mut runner,
        )
        .await
    } else {
        let endpoint_provider = match cfg.ai.endpoints.get(embedding_endpoint) {
            Some(endpoint) => {
                endpoint_embedding_provider(
                    cfg,
                    db.clone(),
                    embedding_endpoint,
                    endpoint,
                    usage_store.clone(),
                    plugin_unbound,
                    &mut runner,
                )
                .await
            }
            None => None,
        };
        if endpoint_provider.is_none() {
            // WQ-8: never fall back to the legacy provider when the user
            // explicitly selected an embedding endpoint. Mixing models and
            // dimensions would silently corrupt the vector index; the
            // actionable diagnostic is emitted by `ai_diagnostics`.
            tracing::warn!(
                "Embedding endpoint '{embedding_endpoint}' cannot serve embeddings; embeddings are disabled. Fix the endpoint or clear ai.embedding.endpoint."
            );
        }
        endpoint_provider
    };

    // 6b. Reasoning provider. F0.5: in plugin runtime mode the default
    // (`hybrid` = user-unset) becomes `ide_sampling` — the MCP client (the
    // IDE) is the primary reasoning via `sampling/createMessage`, with the
    // deprecated-but-working LM bridge and local Ollama as the chain's
    // fallbacks.
    let provider = effective_reasoning_provider(cfg);
    // Endpoint-based Ollama keeps the endpoint URL for the local lane; the
    // legacy provider keeps `ai.embedding.url` and the auto-start behavior.
    let local_endpoint_url = cfg
        .ai
        .endpoints
        .get(cfg.ai.embedding.endpoint.trim())
        .filter(|endpoint| endpoint.kind() == Some(EndpointKind::Ollama))
        .map(|endpoint| endpoint.base_url.trim().to_string())
        .filter(|url| !url.is_empty());
    let local_url = local_endpoint_url.unwrap_or_else(|| cfg.ai.embedding.url.clone());
    let auto_manage_local = cfg.ai.embedding.provider == "ollama";
    let mut local_reasoning: Option<Box<dyn AIProvider>> = None;
    if matches!(
        provider.as_str(),
        "hybrid" | "ollama" | "" | "ide_sampling" | "mcp_sampling"
    ) {
        if auto_manage_local && !plugin_unbound && runner.is_none() && cfg.ai.embedding.auto_start {
            match ibis_ai::ensure_ollama(
                &local_url,
                &local_model,
                cfg.ai.embedding.auto_start,
                cfg.ai.embedding.auto_update,
            )
            .await
            {
                Ok(outcome) => {
                    if let Some(process) = outcome.process {
                        runner = Some(Arc::new(process));
                    }
                }
                Err(e) => tracing::warn!("Ollama chat model ensure failed: {e}"),
            }
        } else if auto_manage_local && cfg.ai.embedding.auto_update && !plugin_unbound {
            let _ = ibis_ai::ensure_ollama(&local_url, &local_model, false, true).await;
        }
        local_reasoning = Some(
            Box::new(OllamaChatProvider::new(&local_model, &local_url)) as Box<dyn AIProvider>
        );
    }

    // Cloud pool members: endpoint names first, legacy clouds otherwise
    // (contracts §2.4/§2.7). The legacy three stay eagerly built so direct
    // `reasoning.provider = gemini|openai_compat|claude` keeps working.
    let mut cloud_providers: HashMap<String, Arc<dyn AIProvider>> = HashMap::new();
    let mut direct_pick: HashMap<String, Arc<dyn AIProvider>> = HashMap::new();
    let mut order = effective_fallback_order(cfg);
    let mut wanted: Vec<String> = vec!["gemini".into(), "openai_compat".into(), "claude".into()];
    for name in &order {
        if !wanted.iter().any(|existing| existing == name) {
            wanted.push(name.clone());
        }
    }
    if cfg.ai.endpoints.contains_key(&provider) && !wanted.iter().any(|name| name == &provider) {
        wanted.push(provider.clone());
    }
    for name in wanted {
        if cloud_providers.contains_key(&name) {
            continue;
        }
        if let Some(endpoint_provider) = named_cloud_provider(cfg, &name, usage_store.clone()).await
        {
            remember_provider(
                &mut direct_pick,
                &mut cloud_providers,
                &name,
                endpoint_provider,
            );
        }
    }
    let mut cloud_primary = cfg.ai.reasoning.resolve_cloud_primary();
    // `routing.cloud_provider` may force an endpoint name (legacy names keep
    // the `resolve_cloud_primary` behavior above).
    let forced = cfg
        .ai
        .reasoning
        .routing
        .cloud_provider
        .trim()
        .to_lowercase();
    if !forced.is_empty() && forced != "auto" {
        let forced_name = if cloud_providers.contains_key(&forced) {
            Some(forced.clone())
        } else {
            let normalized = ibis_ai::cloud_pool::normalize_cloud_name(&forced);
            cloud_providers
                .contains_key(&normalized)
                .then_some(normalized)
        };
        if let Some(name) = forced_name {
            cloud_primary = name;
        }
    }
    if cfg.ai.reasoning.use_ide_provided_models
        || (cfg.ai.reasoning.provider.eq_ignore_ascii_case("cursor")
            && !cfg.ai.endpoints.contains_key("cursor"))
    {
        let cursor = CursorLMProvider::new("");
        if cursor.is_functional().await {
            remember_provider(
                &mut direct_pick,
                &mut cloud_providers,
                "cursor",
                Arc::new(cursor) as Arc<dyn AIProvider>,
            );
            if !order.iter().any(|n| n == "cursor") {
                order.insert(0, "cursor".to_string());
            }
            cloud_primary = "cursor".to_string();
        } else {
            tracing::info!(
                "IDE-provided models enabled but LM bridge not reachable (set IBIS_LM_BRIDGE_URL / start ide-host RPC)"
            );
        }
    }
    let cloud_pool = CloudPool::new(&cloud_primary, &order, cloud_providers).await;

    // 6b switch: pick the reasoning provider. An endpoint name always wins
    // over a built-in with the same spelling (contracts §2.4).
    let reasoning: Option<Arc<dyn AIProvider>> = if cfg.ai.endpoints.contains_key(&provider) {
        match direct_pick.get(&provider) {
            Some(p) => Some(p.clone()),
            None => {
                tracing::warn!(
                    "Reasoning endpoint '{provider}' is not available; see the endpoint diagnostics above"
                );
                None
            }
        }
    } else {
        match provider.as_str() {
            "gemini" | "openai_compat" | "claude" | "cursor" => {
                let name = provider.clone();
                match direct_pick.get(&name) {
                    Some(p) => Some(p.clone()),
                    None => {
                        tracing::warn!("Reasoning provider {name} selected but not configured");
                        None
                    }
                }
            }
            "ollama" => None, // replaced by the local chat provider below
            "none" => {
                tracing::info!("Reasoning provider=none (context-only mode)");
                None
            }
            "ide_sampling" | "mcp_sampling" => {
                // F0.5 chain: sampling → lm_bridge → ollama. The LM bridge is
                // deprecated but still working (`IBIS_LM_BRIDGE_*` only as
                // fallback); Ollama is the final fallback. The bridge reports
                // non-functional without a reachable host probe, Ollama without
                // a running daemon — the chain skips them in order.
                let ollama_leg: Arc<dyn AIProvider> = match local_reasoning.take() {
                    Some(local) => Arc::from(local),
                    None => Arc::new(OllamaChatProvider::new(&local_model, &local_url)),
                };
                let steps: Vec<Arc<dyn AIProvider>> = vec![
                    Arc::new(McpSamplingProvider::new(sampling.clone())),
                    Arc::new(CursorLMProvider::new("")),
                    ollama_leg,
                ];
                let chain = FallbackChain::new(steps, cfg.ai.reasoning.context_only_fallback);
                tracing::info!("Reasoning chain: {}", chain.step_names().join(" → "));
                Some(Arc::new(chain) as Arc<dyn AIProvider>)
            }
            "hybrid" | "" => {
                // D10: per-task local tiers. The map is empty when the local
                // lane is pinned to one model (explicit `model` or
                // `always_smallest_local`); providers are cheap handles, the
                // model is pulled by Ollama only when a tier is first used.
                let tier_models =
                    ibis_settings::resolve_tier_models(&cfg.ai.reasoning, &local_model);
                if !tier_models.is_empty() {
                    tracing::info!(
                        "Local tier routing: {}",
                        tier_models
                            .iter()
                            .map(|(tier, model)| format!("{tier}={model}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    );
                }
                let tiers: Vec<(String, Box<dyn AIProvider>)> = tier_models
                    .into_iter()
                    .map(|(tier, model)| {
                        (
                            tier.as_str().to_string(),
                            Box::new(OllamaChatProvider::new(&model, &local_url))
                                as Box<dyn AIProvider>,
                        )
                    })
                    .collect();
                Some(Arc::new(
                    ReasoningRouter::new(
                        local_reasoning.take(),
                        Some(Box::new(cloud_pool)),
                        RouterConfig {
                            use_cloud_when_no_gpu: cfg.ai.reasoning.routing.use_cloud_when_no_gpu,
                            cpu_only: probe.cpu_only,
                            local_timeout: std::time::Duration::from_millis(
                                cfg.ai.reasoning.routing.local_timeout_ms.max(0) as u64,
                            ),
                            context_only: cfg.ai.reasoning.context_only_fallback,
                        },
                    )
                    .with_local_tiers(tiers),
                ) as Arc<dyn AIProvider>)
            }
            other => {
                tracing::warn!("Unknown reasoning provider: {other}");
                None
            }
        }
    };

    // The ollama case keeps the local chat provider (rebuilt here because the
    // hybrid branch moved the boxed one into the router). An endpoint named
    // `ollama` took the endpoint branch above instead.
    let reasoning = if provider == "ollama" && !cfg.ai.endpoints.contains_key("ollama") {
        Some(Arc::new(OllamaChatProvider::new(&local_model, &local_url)) as Arc<dyn AIProvider>)
    } else {
        reasoning
    };
    // D12: outermost decorator — caches only calls that carry a
    // `ResponseCacheSpec`, everything else passes through untouched.
    let reasoning = reasoning_with_response_cache(cfg, db.clone(), reasoning).await;

    let client = Arc::new(Client::new(embedding, reasoning, runner));

    if !client.is_functional() {
        tracing::warn!(
            "\u{26a0}\u{fe0f}  AI is limited (no local Ollama reasoning/embed and no cloud keys)."
        );
        tracing::warn!(
            "   - Run 'ibis config' or open /settings/ to add keys and enable hybrid AI."
        );
        tracing::warn!("   - ENV keys (GEMINI_API_KEY, OPENAI_API_KEY, ANTHROPIC_API_KEY) are optional overrides only.");
    }

    AiAssembly { client }
}

/// `geminiKeysFromCfg / `GeminiKeysEffective` with the default-RPM fill.
fn effective_gemini_keys(cfg: &Config) -> Vec<ibis_ai::KeyConfig> {
    gemini_keys_from_config(
        cfg.ai.reasoning.gemini_keys_effective(),
        cfg.gemini_default_rpm,
    )
}

/// Gemini per-key RPD usage persistence over the executor
/// (`worker.loadUsageFromDB + `updateDBUsage`; D17: one UPSERT replaces
/// the UPDATE-then-CREATE fallback pair).
struct DbUsageStore(Arc<dyn Executor>);

#[async_trait::async_trait]
impl ibis_ai::UsageStore for DbUsageStore {
    async fn load_requests(&self, usage_id: &str) -> Result<f64, ibis_ai::AiError> {
        if !ibis_db::ids::is_safe_record_id(usage_id) {
            return Ok(0.0);
        }
        let sql = format!("SELECT requests FROM {usage_id};");
        let outcome = match self.0.execute(&sql).await {
            Ok(outcome) => outcome,
            Err(_) => return Ok(0.0),
        };
        #[derive(Debug, SurrealValue)]
        struct RequestsRow {
            requests: Option<ibis_db::value::F64>,
        }
        let rows = ibis_db::value::decode_row_list::<RequestsRow>(
            outcome.first().unwrap_or(&ibis_db::value::Value::None),
            &sql,
        )
        .unwrap_or_default();
        Ok(rows
            .first()
            .and_then(|r| r.requests)
            .map(|v| v.get())
            .unwrap_or(0.0))
    }

    async fn save_requests(
        &self,
        usage_id: &str,
        requests: i64,
        owner: &str,
    ) -> Result<(), ibis_ai::AiError> {
        if !ibis_db::ids::is_safe_record_id(usage_id) {
            return Ok(());
        }
        let sql = format!(
            "UPSERT {usage_id} SET requests = $req, owner = $owner, last_updated = time::now();"
        );
        let mut vars = Vars::new();
        vars.insert("req".into(), ibis_db::value::Value::from_t(requests));
        vars.insert("owner".into(), ibis_db::value::Value::from_t(owner));
        self.0
            .smart_query(&sql, vars)
            .await
            .map_err(|e| ibis_ai::AiError::other(e.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use axum::{routing::post, Json, Router};
    use ibis_ai::{Content, GenerationConfig};
    use ibis_core::config::{EndpointModels, GeminiKeyConfig, Redacted};
    use ibis_core::reasoning::{normalize_ai_config, normalize_reasoning_config};

    use super::*;

    fn legacy_config_with_all_clouds() -> Config {
        let mut cfg = Config::default();
        cfg.ai.reasoning.clouds.gemini.keys = vec![GeminiKeyConfig {
            key: "g-key".into(),
            rpm: 30,
            ..Default::default()
        }];
        cfg.ai.reasoning.clouds.openai_compat.api_key = "oa-key".into();
        cfg.ai.reasoning.clouds.openai_compat.base_url = "https://oa.example/v1".into();
        cfg.ai.reasoning.clouds.openai_compat.model = "oa-model".into();
        cfg.ai.reasoning.clouds.claude.api_key = "cl-key".into();
        cfg.ai.reasoning.clouds.claude.model = "cl-model".into();
        cfg.ai.reasoning.model = "gemini-model".into();
        cfg.ai.embedding.provider = "gemini".into();
        cfg.ai.embedding.model = "gemini-embed".into();
        normalize_reasoning_config(&mut cfg.ai.reasoning, 100);
        cfg
    }

    /// Contracts §2.8: a legacy config and its migrated form must produce the
    /// same provider descriptors (names, models, base URLs, kinds).
    #[test]
    fn descriptors_match_between_legacy_and_migrated_configs() {
        let legacy = legacy_config_with_all_clouds();
        let legacy_descriptors = ai_descriptors(&legacy);

        let mut migrated = legacy.clone();
        normalize_ai_config(&mut migrated);
        assert_eq!(legacy_descriptors, ai_descriptors(&migrated));

        for name in ["gemini", "openai_compat", "claude"] {
            assert!(
                legacy_descriptors
                    .iter()
                    .any(|descriptor| descriptor.role == "cloud" && descriptor.name == name),
                "missing cloud descriptor {name}: {legacy_descriptors:?}"
            );
        }

        let embedding = legacy_descriptors
            .iter()
            .find(|descriptor| descriptor.role == "embedding")
            .expect("embedding descriptor");
        assert_eq!(embedding.name, "gemini");
        assert_eq!(embedding.model, "gemini-embed");
        assert_eq!(embedding.kind, "gemini");
        assert_eq!(
            embedding.base_url,
            ibis_core::reasoning::LEGACY_GEMINI_BASE_URL
        );
    }

    #[test]
    fn default_ollama_embedding_descriptor_is_stable() {
        let descriptors = ai_descriptors(&Config::default());
        let embedding = descriptors
            .iter()
            .find(|descriptor| descriptor.role == "embedding")
            .expect("embedding descriptor");
        assert_eq!(embedding.name, "ollama");
        assert_eq!(embedding.model, "nomic-embed-text");
        assert_eq!(embedding.base_url, "http://127.0.0.1:11434");
        assert_eq!(embedding.kind, "ollama");
    }

    /// WQ-8 A10: only a loopback URL may auto-start a local Ollama; the check
    /// accepts the scheme-less and port-bearing forms the config allows.
    #[test]
    fn loopback_url_detection() {
        for url in [
            "http://localhost:11434",
            "http://localhost",
            "localhost:11434",
            "localhost",
            "http://127.0.0.1:11434",
            "127.0.0.1:11434",
            "127.0.0.1",
            "http://[::1]:11434",
            "[::1]:11434",
            "::1",
            "http://user:pass@127.0.0.1:11434/v1",
            "  http://127.0.0.1:11434/v1/  ",
        ] {
            assert!(is_loopback_url(url), "expected loopback: {url}");
        }
        for url in [
            "",
            "   ",
            "http://10.0.0.5:11434",
            "10.0.0.5:11434",
            "https://ollama.example.com",
            "ollama.example.com:11434",
            "http://127.0.0.1.example.com:11434",
        ] {
            assert!(!is_loopback_url(url), "expected remote: {url}");
        }
    }

    /// WQ-8 A10: the auto-start decision never fires in a plugin-unbound
    /// runtime, when auto-start is off, or for a remote endpoint.
    #[test]
    fn endpoint_ollama_autostart_decision() {
        assert!(endpoint_ollama_should_autostart(
            false,
            true,
            "http://127.0.0.1:11434"
        ));
        assert!(!endpoint_ollama_should_autostart(
            true,
            true,
            "http://127.0.0.1:11434"
        ));
        assert!(!endpoint_ollama_should_autostart(
            false,
            false,
            "http://127.0.0.1:11434"
        ));
        assert!(!endpoint_ollama_should_autostart(
            false,
            true,
            "https://ollama.example.com"
        ));
    }

    /// S5: agent-kind endpoints are visible to diagnostics/equivalence
    /// descriptors; the provider itself is built by
    /// [`agent_reasoning_provider`].
    #[test]
    fn agent_endpoint_descriptor_is_visible() {
        let mut cfg = Config::default();
        cfg.ai.reasoning.provider = "opencode-free".into();
        cfg.ai.endpoints.insert(
            "opencode-free".into(),
            EndpointConfig {
                kind: "opencode".into(),
                backend: "opencode".into(),
                models: EndpointModels {
                    chat: "opencode/kimi-k2.5-free".into(),
                    ..Default::default()
                },
                cost: "free".into(),
                ..Default::default()
            },
        );
        let descriptors = ai_descriptors(&cfg);
        let reasoning = descriptors
            .iter()
            .find(|descriptor| descriptor.role == "reasoning" && descriptor.name == "opencode-free")
            .expect("agent reasoning descriptor");
        assert_eq!(reasoning.model, "opencode/kimi-k2.5-free");
        assert_eq!(reasoning.kind, "opencode");
        assert_eq!(reasoning.base_url, "");
    }

    /// S5: a disabled backend or an excluded vendor is never wired silently.
    #[test]
    fn disabled_or_excluded_agent_backends_are_not_wired() {
        let endpoint = EndpointConfig {
            kind: "opencode".into(),
            backend: "opencode".into(),
            models: EndpointModels {
                chat: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = Config::default();
        assert!(
            agent_reasoning_provider(&cfg, "opencode-free", &endpoint).is_none(),
            "agent backends default to disabled"
        );

        let mut enabled = Config::default();
        let mut opencode = ibis_core::config::AgentBackendConfig::for_key("opencode");
        opencode.enabled = true;
        enabled
            .ai
            .agent_backends
            .insert("opencode".into(), opencode);
        assert!(
            agent_reasoning_provider(&enabled, "opencode-free", &endpoint).is_some(),
            "an enabled, constrainable backend must be wired"
        );

        let pi_endpoint = EndpointConfig {
            kind: "pi".into(),
            backend: "pi".into(),
            models: EndpointModels {
                chat: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pi = ibis_core::config::AgentBackendConfig::for_key("pi");
        pi.enabled = true;
        enabled.ai.agent_backends.insert("pi".into(), pi);
        assert!(
            agent_reasoning_provider(&enabled, "pi", &pi_endpoint).is_none(),
            "pi has no approval gate and must stay excluded from reasoning"
        );
    }

    /// Endpoint-based selection: `ai.embedding.endpoint` and
    /// `ai.reasoning.provider` naming an endpoint win over the built-ins.
    #[test]
    fn descriptors_resolve_endpoint_based_reasoning_and_embedding() {
        let mut cfg = Config::default();
        cfg.ai.reasoning.provider = "fast".into();
        cfg.ai.reasoning.routing.cloud_fallback_order = vec!["fast".into()];
        cfg.ai.embedding.endpoint = "embed".into();
        cfg.ai.embedding.model = String::new();
        cfg.ai.embedding.dimensions = 1024;
        cfg.ai.endpoints.insert(
            "fast".into(),
            EndpointConfig {
                kind: "openai_chat".into(),
                base_url: "https://api.example/v1".into(),
                api_key: Redacted::new("k".into()),
                models: EndpointModels {
                    chat: "chat-a".into(),
                    embed: String::new(),
                },
                ..Default::default()
            },
        );
        cfg.ai.endpoints.insert(
            "embed".into(),
            EndpointConfig {
                kind: "openai_embed".into(),
                base_url: "https://embed.example/v1".into(),
                api_key: Redacted::new("k".into()),
                models: EndpointModels {
                    chat: String::new(),
                    embed: "embed-a".into(),
                },
                dimensions: Some(1024),
                ..Default::default()
            },
        );

        let descriptors = ai_descriptors(&cfg);
        assert!(descriptors.contains(&AiProviderDescriptor {
            role: "embedding",
            name: "embed".into(),
            model: "embed-a".into(),
            base_url: "https://embed.example/v1".into(),
            kind: "openai_embed".into(),
        }));
        assert!(descriptors.contains(&AiProviderDescriptor {
            role: "reasoning",
            name: "fast".into(),
            model: "chat-a".into(),
            base_url: "https://api.example/v1".into(),
            kind: "openai_chat".into(),
        }));
        assert!(descriptors.contains(&AiProviderDescriptor {
            role: "cloud",
            name: "fast".into(),
            model: "chat-a".into(),
            base_url: "https://api.example/v1".into(),
            kind: "openai_chat".into(),
        }));
    }

    /// WQ-8: an explicitly selected embedding endpoint never falls back to the
    /// legacy provider — mixing models/dimensions is a silent correctness bug.
    #[test]
    fn explicit_embedding_endpoint_never_falls_back_to_legacy() {
        let mut cfg = Config::default();
        cfg.ai.embedding.provider = "ollama".into();
        cfg.ai.embedding.endpoint = "chat-only".into();
        cfg.ai.endpoints.insert(
            "chat-only".into(),
            EndpointConfig {
                kind: "openai_chat".into(),
                base_url: "https://api.example/v1".into(),
                api_key: ibis_core::config::Redacted::new("k".into()),
                models: EndpointModels {
                    chat: "m".into(),
                    embed: String::new(),
                },
                ..Default::default()
            },
        );
        assert!(
            ai_descriptors(&cfg)
                .iter()
                .all(|descriptor| descriptor.role != "embedding"),
            "a chat-only endpoint must disable embeddings, not fall back"
        );
        let diagnostics = ai_diagnostics(&cfg);
        assert!(
            diagnostics
                .iter()
                .any(|message| message.contains("embeddings are disabled")),
            "{diagnostics:?}"
        );

        // An embed-capable endpoint is still described normally.
        cfg.ai.endpoints.insert(
            "embed".into(),
            EndpointConfig {
                kind: "openai_embed".into(),
                base_url: "https://api.example/v1".into(),
                auth: "none".into(),
                models: EndpointModels {
                    chat: String::new(),
                    embed: "e".into(),
                },
                ..Default::default()
            },
        );
        cfg.ai.embedding.endpoint = "embed".into();
        cfg.ai.embedding.model = String::new();
        let embedding = ai_descriptors(&cfg)
            .into_iter()
            .find(|descriptor| descriptor.role == "embedding")
            .expect("embedding descriptor");
        assert_eq!(embedding.name, "embed");
        assert_eq!(embedding.model, "e");
    }

    /// Unknown endpoints/fallback entries and agent reasoning are warnings,
    /// never panics; the descriptor list skips them.
    #[test]
    fn diagnostics_warn_without_panicking() {
        let mut cfg = Config::default();
        cfg.ai.embedding.endpoint = "missing".into();
        cfg.ai.reasoning.provider = "agent".into();
        cfg.ai.endpoints.insert(
            "agent".into(),
            EndpointConfig {
                kind: "opencode".into(),
                models: EndpointModels {
                    chat: "free".into(),
                    embed: String::new(),
                },
                ..Default::default()
            },
        );
        cfg.ai.reasoning.routing.cloud_fallback_order = vec!["ghost".into()];

        let diagnostics = ai_diagnostics(&cfg);
        assert!(
            diagnostics
                .iter()
                .any(|message| message.contains("ai.embedding.endpoint 'missing'")),
            "{diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|message| message.contains("disabled in ai.agent_backends")),
            "{diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .any(|message| message.contains("'ghost'")),
            "{diagnostics:?}"
        );
        let agent = ai_descriptors(&cfg)
            .into_iter()
            .find(|descriptor| descriptor.name == "agent")
            .expect("agent descriptor");
        assert_eq!(agent.kind, "opencode");
        assert_eq!(agent.model, "free");
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock server");
        });
        format!("http://{addr}")
    }

    /// Endpoint-based construction (no live network): both providers come from
    /// `ai.endpoints` and speak the OpenAI wire format.
    #[tokio::test]
    async fn assemble_ai_builds_registry_endpoints() {
        let app = Router::new()
            .route(
                "/v1/embeddings",
                post(|| async {
                    Json(serde_json::json!({
                        "data": [{"embedding": [0.1, 0.2, 0.3], "index": 0}]
                    }))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async {
                    Json(serde_json::json!({
                        "choices": [{"message": {"role": "assistant", "content": "ok"}}]
                    }))
                }),
            );
        let base = serve(app).await;

        let mut cfg = Config::default();
        cfg.ai.embedding.url = base.clone();
        cfg.ai.embedding.endpoint = "embed".into();
        cfg.ai.embedding.model = String::new();
        cfg.ai.embedding.dimensions = 3;
        cfg.ai.endpoints.insert(
            "embed".into(),
            EndpointConfig {
                kind: "openai_embed".into(),
                base_url: format!("{base}/v1"),
                auth: "none".into(),
                models: EndpointModels {
                    chat: String::new(),
                    embed: "embed-a".into(),
                },
                dimensions: Some(3),
                ..Default::default()
            },
        );
        cfg.ai.reasoning.provider = "chat".into();
        cfg.ai.reasoning.routing.cloud_fallback_order = vec!["chat".into()];
        cfg.ai.endpoints.insert(
            "chat".into(),
            EndpointConfig {
                kind: "openai_chat".into(),
                base_url: format!("{base}/v1"),
                auth: "none".into(),
                models: EndpointModels {
                    chat: "chat-a".into(),
                    embed: String::new(),
                },
                ..Default::default()
            },
        );

        let sampling: Arc<dyn SamplingTransport> =
            Arc::new(crate::sampling::SamplingSessionRegistry::new());
        let assembly = assemble_ai(&cfg, None, true, sampling).await;
        let vector = assembly
            .client
            .embed_text("hello")
            .await
            .expect("embedding");
        assert_eq!(vector, vec![0.1, 0.2, 0.3]);

        let candidate = assembly
            .client
            .generate_content(&[Content::text("hi")], GenerationConfig::default())
            .await
            .expect("chat");
        assert_eq!(candidate.content.joined_text(), "ok");
    }

    /// WQ-8 R2: the Gemini endpoint pool sends the configured dimension as
    /// `outputDimensionality` (and the endpoint's Gemini embedding model).
    #[tokio::test]
    async fn gemini_endpoint_pool_sends_configured_dimensions() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let handler_state = captured.clone();
        let app = Router::new().route(
            "/models/gemini-embedding-001:batchEmbedContents",
            post(move |req: axum::extract::Request| {
                let captured = handler_state.clone();
                async move {
                    let query = req.uri().query().unwrap_or_default().to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap()
                        .to_vec();
                    captured
                        .lock()
                        .unwrap()
                        .push(format!("{query}\n{}", String::from_utf8_lossy(&body)));
                    Json(serde_json::json!({"embeddings":[{"values":[0.1, 0.2]}]}))
                }
            }),
        );
        let base = serve(app).await;

        let mut cfg = Config::default();
        cfg.ai.embedding.dimensions = 1024;
        cfg.ai.embedding.model = "gemini-embedding-001".into();
        let endpoint = EndpointConfig {
            kind: "gemini".into(),
            base_url: base,
            auth: "none".into(),
            models: EndpointModels {
                chat: "gemini-3.6-flash".into(),
                embed: String::new(),
            },
            keys: vec![GeminiKeyConfig {
                key: "pool-key".into(),
                rpm: 6000,
                ..Default::default()
            }],
            ..Default::default()
        };

        let provider =
            endpoint_embedding_provider(&cfg, None, "gemini", &endpoint, None, false, &mut None)
                .await
                .expect("gemini pool provider");
        let vector = provider.embed_text("hello").await.expect("embedding");
        assert_eq!(vector, vec![0.1, 0.2]);
        provider.stop().await;

        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert!(captured[0].contains("key=pool-key"), "{}", captured[0]);
        let body = captured[0].split_once('\n').unwrap().1;
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            payload["requests"][0]["model"],
            "models/gemini-embedding-001"
        );
        assert_eq!(payload["requests"][0]["outputDimensionality"], 1024);
    }

    /// WQ-8 R2: the default 768 path is byte-identical — the pool keeps its
    /// pinned model and omits `outputDimensionality`.
    #[tokio::test]
    async fn gemini_endpoint_pool_default_omits_output_dimensionality() {
        let captured = Arc::new(std::sync::Mutex::new(String::new()));
        let handler_state = captured.clone();
        let app = Router::new().route(
            "/models/text-embedding-004:batchEmbedContents",
            post(move |req: axum::extract::Request| {
                let captured = handler_state.clone();
                async move {
                    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap()
                        .to_vec();
                    *captured.lock().unwrap() = String::from_utf8_lossy(&body).into_owned();
                    Json(serde_json::json!({"embeddings":[{"values":[0.1, 0.2]}]}))
                }
            }),
        );
        let base = serve(app).await;

        let cfg = Config::default();
        assert_eq!(
            cfg.ai.embedding.dimensions,
            ibis_core::config::DEFAULT_EMBEDDING_DIMENSIONS
        );
        let endpoint = EndpointConfig {
            kind: "gemini".into(),
            base_url: base,
            auth: "none".into(),
            models: EndpointModels {
                chat: "gemini-3.6-flash".into(),
                embed: String::new(),
            },
            keys: vec![GeminiKeyConfig {
                key: "pool-key".into(),
                rpm: 6000,
                ..Default::default()
            }],
            ..Default::default()
        };

        let provider =
            endpoint_embedding_provider(&cfg, None, "gemini", &endpoint, None, false, &mut None)
                .await
                .expect("gemini pool provider");
        provider.embed_text("hello").await.expect("embedding");
        provider.stop().await;

        let body = captured.lock().unwrap().clone();
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["requests"][0]["model"], "models/text-embedding-004");
        assert!(
            payload["requests"][0].get("outputDimensionality").is_none(),
            "{body}"
        );
    }

    /// WQ-8 R2: the endpoint's own Gemini model is honored even when the legacy
    /// `ai.embedding.model` default (an Ollama model) is still configured.
    #[test]
    fn gemini_pool_model_resolution_skips_ollama_defaults() {
        let mut cfg = Config::default();
        assert_eq!(cfg.ai.embedding.model, "nomic-embed-text");
        let endpoint = EndpointConfig {
            models: EndpointModels {
                chat: String::new(),
                embed: "models/gemini-embedding-001".into(),
            },
            ..Default::default()
        };
        assert_eq!(
            gemini_pool_embed_model(&cfg, &endpoint).as_deref(),
            Some("models/gemini-embedding-001")
        );

        cfg.ai.embedding.model = "text-embedding-004".into();
        assert_eq!(
            gemini_pool_embed_model(&cfg, &endpoint).as_deref(),
            Some("text-embedding-004")
        );

        cfg.ai.embedding.model = "nomic-embed-text".into();
        assert!(gemini_pool_embed_model(&cfg, &EndpointConfig::default()).is_none());
    }

    /// WQ-8 R2 live probe through the real server wiring: a Gemini embedding
    /// endpoint with dimension 1024 returns 1024-wide vectors. Ignored by
    /// default; needs `GEMINI_API_KEY`.
    #[tokio::test]
    #[ignore = "live: needs GEMINI_API_KEY"]
    async fn gemini_endpoint_pool_live_honors_1024_dimensions() {
        let Ok(raw) = std::env::var("GEMINI_API_KEY") else {
            eprintln!("GEMINI_API_KEY is not set; skipping the live Gemini endpoint probe");
            return;
        };
        let key = raw.split(',').next().unwrap_or_default().trim().to_string();
        if key.is_empty() {
            eprintln!("GEMINI_API_KEY is empty; skipping the live Gemini endpoint probe");
            return;
        }

        let mut cfg = Config::default();
        cfg.ai.embedding.endpoint = "gemini".into();
        cfg.ai.embedding.model = "gemini-embedding-001".into();
        cfg.ai.embedding.dimensions = 1024;
        let endpoint = EndpointConfig {
            kind: "gemini".into(),
            auth: "query".into(),
            models: EndpointModels {
                chat: "gemini-3.6-flash".into(),
                embed: String::new(),
            },
            keys: vec![GeminiKeyConfig {
                key,
                rpm: 60,
                ..Default::default()
            }],
            ..Default::default()
        };

        let provider =
            endpoint_embedding_provider(&cfg, None, "gemini", &endpoint, None, false, &mut None)
                .await
                .expect("gemini pool provider");
        let vectors = provider
            .batch_embed_text(&["dimension probe".to_string()])
            .await
            .expect("live Gemini embedding");
        assert_eq!(vectors.len(), 1);
        assert_eq!(
            vectors[0].len(),
            1024,
            "ai.embedding.dimensions=1024 must return 1024 values"
        );
        eprintln!(
            "live Gemini endpoint embedding: endpoint=gemini model=gemini-embedding-001 dims={}",
            vectors[0].len()
        );
        provider.stop().await;
    }

    pub(crate) async fn test_state(cfg: Config) -> AppState {
        let cfg = Arc::new(cfg);
        let db: Option<Arc<dyn Executor>> = None;
        let ticket = crate::assembly::assemble_ticketing(db.clone()).await.0;
        let repopr = crate::assembly::assemble_repopr(&ticket.config().clone());
        AppState {
            cfg: Arc::new(RwLock::new((*cfg).clone())),
            db: Arc::new(RwLock::new(db)),
            search: Arc::new(RwLock::new(Arc::new(SearchService::new(None, None)))),
            ai: Arc::new(RwLock::new(Arc::new(Client::new(None, None, None)))),
            ticket,
            repopr,
            sessions: Mutex::new(HashMap::new()),
            repo_ids: Arc::new(RwLock::new(HashMap::new())),
            ingestion: Arc::new(ProjectIngestionManager::new(cfg.clone(), None)),
            active_repos: Vec::new(),
            db_process: Mutex::new(None),
            resource_subs: crate::resources::ResourceSubscriptions::default(),
            sampling: Arc::new(crate::sampling::SamplingSessionRegistry::new()),
            tasks: Mutex::new(None),
            task_shutdown: tokio_util::sync::CancellationToken::new(),
            tool_discovery: crate::tool_discovery::ToolDiscovery::new(false),
        }
    }

    /// WQ-12 hooks: a transcript that carries the repo root resolves the
    /// configured project even when several projects are configured.
    #[tokio::test]
    async fn workspace_resolution_picks_the_configured_project() {
        let ibis_dir = tempfile::tempdir().expect("ibis tempdir");
        let rpt_dir = tempfile::tempdir().expect("rpt tempdir");
        let ibis_path = ibis_dir.path().to_string_lossy().to_string();
        let rpt_path = rpt_dir.path().to_string_lossy().to_string();
        let cfg = Config {
            projects: vec![
                ibis_core::config::ProjectConfig {
                    name: "ibis".into(),
                    key: "ibis".into(),
                    working_repo_path: ibis_path.clone(),
                    ..Default::default()
                },
                ibis_core::config::ProjectConfig {
                    name: "rpt-studio".into(),
                    key: "github.com/fatterdev/rpt-studio-private".into(),
                    working_repo_path: rpt_path.clone(),
                    ..Default::default()
                },
            ],
            ..Config::default()
        };
        let state = test_state(cfg).await;

        assert_eq!(
            state
                .resolve_memory_write_project_for_workspace("", &ibis_path)
                .expect("ibis"),
            "ibis"
        );
        assert_eq!(
            state
                .resolve_memory_write_project_for_workspace("", &rpt_path)
                .expect("rpt-studio"),
            "github.com/fatterdev/rpt-studio-private"
        );
        assert_eq!(
            state
                .resolve_memory_write_project_for_workspace("ibis", &rpt_path)
                .expect("explicit wins"),
            "ibis"
        );
        assert!(
            state
                .resolve_memory_write_project_for_workspace("", &format!("{rpt_path}-unknown"))
                .is_err(),
            "an unknown root keeps the multi-project ambiguity error"
        );
        #[cfg(windows)]
        {
            // Windows-only normalization: case and trailing separator.
            let varied = format!("{}\\", ibis_path.to_uppercase());
            assert_eq!(
                state
                    .resolve_memory_write_project_for_workspace("", &varied)
                    .expect("case/separator"),
                "ibis"
            );
        }
    }

    /// Contracts §5.3: `rebuild_ai` swaps the cell, rebuilds search over the
    /// new snapshot, and readers see the new client.
    #[tokio::test]
    async fn rebuild_ai_swaps_snapshot_and_rebuilds_search() {
        let mut cfg = Config::default();
        cfg.ai.embedding.url = "http://127.0.0.1:1".into();
        cfg.ai.embedding.provider = "gemini".into();
        cfg.ai.reasoning.provider = "none".into();
        let state = test_state(cfg).await;

        let before = state.ai();
        let search_before = state.search();
        state.rebuild_ai().await.expect("rebuild");

        let after = state.ai();
        assert!(!Arc::ptr_eq(&before, &after));
        assert!(Arc::ptr_eq(&after, &state.ai()));
        assert!(!Arc::ptr_eq(&search_before, &state.search()));
    }

    /// WQ-9 T0.2: `rebuild_search` installs the resolved dynamics settings
    /// (WQ-12 T0.1 default: enabled in shadow, every subsystem off; explicit
    /// enforce is visible to readers).
    #[tokio::test]
    async fn dynamics_settings_follow_memory_dynamics_config() {
        let state = test_state(Config::default()).await;
        state.rebuild_search();
        let defaults = state.dynamics();
        assert!(defaults.enabled);
        assert!(defaults.is_active());
        assert!(defaults.is_shadow());
        assert!(!defaults.is_enforce());
        assert!(!defaults.ingest);
        assert!(!defaults.retrieval);
        assert_eq!(defaults.fast_weights.slots, 16);

        let mut cfg = Config::default();
        cfg.memory.dynamics.enabled = true;
        cfg.memory.dynamics.mode = "enforce".into();
        cfg.memory.dynamics.retrieval.enabled = true;
        let state = test_state(cfg).await;
        state.rebuild_search();
        let enabled = state.dynamics();
        assert!(enabled.enabled);
        assert!(enabled.is_enforce());
        assert!(enabled.retrieval);
        assert!(state.search().dynamics.is_enforce());
    }

    // --- WQ-8 R1: per-endpoint pricing ------------------------------------

    /// Contracts §2.2/§10: `free|subscription` -> $0, `paid` with prices ->
    /// the configured USD/MTok, `paid` without prices -> blended (`None`).
    #[test]
    fn endpoint_cost_hint_maps_the_billing_class() {
        let mut endpoint = EndpointConfig::default();
        assert_eq!(
            endpoint_cost_hint(&endpoint),
            None,
            "paid without prices keeps the blended path"
        );

        endpoint.cost = "free".into();
        assert_eq!(endpoint_cost_hint(&endpoint), Some(CostHint::FREE));
        endpoint.cost = "subscription".into();
        assert_eq!(endpoint_cost_hint(&endpoint), Some(CostHint::FREE));

        endpoint.cost = "paid".into();
        endpoint.usd_per_mtok_in = Some(2.0);
        endpoint.usd_per_mtok_out = Some(8.0);
        assert_eq!(endpoint_cost_hint(&endpoint), Some(CostHint::new(2.0, 8.0)));

        // A missing side is $0, never a silent blend.
        endpoint.usd_per_mtok_in = None;
        assert_eq!(endpoint_cost_hint(&endpoint), Some(CostHint::new(0.0, 8.0)));
    }

    /// The HTTP dialect provider carries the endpoint hint into the call
    /// sites that bill it.
    #[test]
    fn http_endpoint_provider_carries_the_endpoint_hint() {
        let mut endpoint = EndpointConfig {
            kind: "openai_chat".into(),
            base_url: "https://api.example/v1".into(),
            models: EndpointModels {
                chat: "m".into(),
                ..Default::default()
            },
            cost: "paid".into(),
            ..Default::default()
        };
        endpoint.usd_per_mtok_in = Some(0.25);
        endpoint.usd_per_mtok_out = Some(1.0);
        let provider = http_endpoint_provider("paid", &endpoint, "m", None).expect("HTTP provider");
        assert_eq!(provider.cost_hint(), Some(CostHint::new(0.25, 1.0)));

        endpoint.cost = "free".into();
        let free = http_endpoint_provider("free", &endpoint, "m", None).expect("HTTP provider");
        assert_eq!(free.cost_hint(), Some(CostHint::FREE));

        endpoint.cost = "paid".into();
        endpoint.usd_per_mtok_in = None;
        endpoint.usd_per_mtok_out = None;
        let blended =
            http_endpoint_provider("blended", &endpoint, "m", None).expect("HTTP provider");
        assert_eq!(blended.cost_hint(), None);
    }

    /// An agent endpoint defaults to the free/subscription hint and only an
    /// explicit price replaces it.
    #[test]
    fn agent_reasoning_endpoint_carries_the_free_hint() {
        let mut cfg = Config::default();
        let mut opencode = ibis_core::config::AgentBackendConfig::for_key("opencode");
        opencode.enabled = true;
        cfg.ai.agent_backends.insert("opencode".into(), opencode);
        let endpoint = EndpointConfig {
            kind: "opencode".into(),
            backend: "opencode".into(),
            models: EndpointModels {
                chat: "m".into(),
                ..Default::default()
            },
            cost: "subscription".into(),
            ..Default::default()
        };
        let provider =
            agent_reasoning_provider(&cfg, "opencode-free", &endpoint).expect("agent provider");
        assert_eq!(provider.cost_hint(), Some(CostHint::FREE));

        let mut paid = endpoint.clone();
        paid.cost = "paid".into();
        paid.usd_per_mtok_in = Some(1.5);
        paid.usd_per_mtok_out = Some(6.0);
        let provider =
            agent_reasoning_provider(&cfg, "opencode-paid", &paid).expect("agent provider");
        assert_eq!(provider.cost_hint(), Some(CostHint::new(1.5, 6.0)));
    }

    /// An explicit local Ollama reasoning endpoint records $0 by default; a
    /// configured price overrides it.
    #[tokio::test]
    async fn ollama_endpoint_reasoning_carries_the_free_hint() {
        let cfg = Config::default();
        let endpoint = EndpointConfig {
            kind: "ollama".into(),
            base_url: "http://127.0.0.1:11434".into(),
            models: EndpointModels {
                chat: "local-model".into(),
                ..Default::default()
            },
            cost: "free".into(),
            ..Default::default()
        };
        let provider = endpoint_reasoning_provider(&cfg, "local", &endpoint, None)
            .await
            .expect("ollama reasoning provider");
        assert_eq!(provider.cost_hint(), Some(CostHint::FREE));

        let mut priced = endpoint.clone();
        priced.cost = "paid".into();
        priced.usd_per_mtok_in = Some(0.1);
        priced.usd_per_mtok_out = Some(0.4);
        let provider = endpoint_reasoning_provider(&cfg, "local", &priced, None)
            .await
            .expect("ollama reasoning provider");
        assert_eq!(provider.cost_hint(), Some(CostHint::new(0.1, 0.4)));
    }

    struct HintedProvider(Option<CostHint>);

    #[async_trait::async_trait]
    impl ibis_ai::AIProvider for HintedProvider {
        fn name(&self) -> &str {
            "hinted"
        }
        fn cost_hint(&self) -> Option<CostHint> {
            self.0
        }
        async fn is_functional(&self) -> bool {
            true
        }
    }

    /// The role-ambiguous client adapter resolves the hint from the provider
    /// that actually serves each role.
    #[test]
    fn client_adapter_resolves_role_hints() {
        let client = Client::new(
            Some(Arc::new(HintedProvider(Some(CostHint::FREE))) as Arc<dyn AIProvider>),
            Some(Arc::new(HintedProvider(Some(CostHint::new(3.0, 15.0)))) as Arc<dyn AIProvider>),
            None,
        );
        let adapter = ClientAIAdapter(Arc::new(client));
        assert_eq!(adapter.embedding_cost_hint(), Some(CostHint::FREE));
        assert_eq!(
            adapter.reasoning_cost_hint(),
            Some(CostHint::new(3.0, 15.0))
        );
        // The adapter cannot know a role from the generic accessor.
        assert_eq!(adapter.cost_hint(), None);
    }

    /// F7 regression: the adapter must forward `batch_embed_text` to the
    /// client's embedding provider. The trait default returns `unsupported`,
    /// which silently left every ingested code chunk without a vector.
    struct BatchEmbedProvider;

    #[async_trait::async_trait]
    impl ibis_ai::AIProvider for BatchEmbedProvider {
        fn name(&self) -> &str {
            "batch-embed"
        }
        async fn is_functional(&self) -> bool {
            true
        }
        async fn embed_text(&self, text: &str) -> Result<Vec<f32>, ibis_ai::AiError> {
            Ok(vec![text.len() as f32])
        }
        async fn batch_embed_text(
            &self,
            texts: &[String],
        ) -> Result<Vec<Vec<f32>>, ibis_ai::AiError> {
            Ok(texts.iter().map(|text| vec![text.len() as f32]).collect())
        }
    }

    #[tokio::test]
    async fn client_adapter_forwards_batch_embeddings() {
        let client = Client::new(
            Some(Arc::new(BatchEmbedProvider) as Arc<dyn ibis_ai::AIProvider>),
            None,
            None,
        );
        let adapter = ClientAIAdapter(Arc::new(client));
        let vectors = adapter
            .batch_embed_text(&["a".to_string(), "bb".to_string()])
            .await
            .expect("batch embeddings");
        assert_eq!(vectors, vec![vec![1.0], vec![2.0]]);
    }
}
