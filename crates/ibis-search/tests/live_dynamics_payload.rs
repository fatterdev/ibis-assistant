//! Live T4.2 payload gates: the session-context token budget, tier counts,
//! additive search fields, access-log session wiring and the lossless
//! export/import dynamics round-trip.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). Skips gracefully when unreachable unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::types::{Candidate, Content, GenerationConfig};
use ibis_ai::{AIProvider, AiError};
use ibis_core::config::MemoryDynamicsConfig;
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::dynamics::DynamicsSettings;
use ibis_search::memory::export::MemoryExportParams;
use ibis_search::memory::payload::estimate_memory_tokens;
use ibis_search::memory::{MemoryListParams, MemorySearchParams};
use ibis_search::SearchService;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 8;

struct FixedEmbedding;

#[async_trait]
impl AIProvider for FixedEmbedding {
    fn name(&self) -> &str {
        "fixed"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
        let mut vector = vec![0.0; DIM];
        vector[0] = 1.0;
        Ok(vector)
    }

    async fn generate_content(
        &self,
        _contents: &[Content],
        _config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        Err(AiError::NotConfigured {
            provider: "fixed".to_string(),
        })
    }
}

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t42_{}", uuid::Uuid::new_v4().simple());
    let exec = match SurrealDbExecutor::connect(&url, NS, &db_name, "root", "root").await {
        Ok(exec) => exec,
        Err(err) => {
            if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("live: SurrealDB not reachable ({err}), skipping");
            return None;
        }
    };
    let exec = Arc::new(exec) as Arc<dyn Executor>;
    schema::init_schema_with_dimension(exec.as_ref(), DIM)
        .await
        .expect("init schema at the configured dimension");
    Some((exec, db_name))
}

async fn cleanup(exec: &Arc<dyn Executor>, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn service(exec: Arc<dyn Executor>) -> SearchService {
    service_with_budget(exec, 128, 128, 128)
}

fn service_with_expand_cap(exec: Arc<dyn Executor>, expand_cap: u32) -> SearchService {
    service_with_budget(exec, 128, 128, expand_cap)
}

fn service_with_budget(
    exec: Arc<dyn Executor>,
    session_cap: u32,
    search_cap: u32,
    expand_cap: u32,
) -> SearchService {
    let mut service = SearchService::new(Some(exec), Some(Arc::new(FixedEmbedding)));
    service.dynamics = DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: "enforce".to_string(),
        payload_budget: ibis_core::config::MemoryDynamicsPayloadBudgetConfig {
            session_context_max_tokens: session_cap,
            memory_search_max_tokens: search_cap,
            memory_expand_max_tokens: expand_cap,
            ..Default::default()
        },
        ..Default::default()
    });
    service
}

fn memory_params(index: usize) -> AddMemoryParams {
    let mut embedding = vec![0.0; DIM];
    embedding[0] = 1.0;
    AddMemoryParams {
        project_name: "repo:⟨golden⟩".to_string(),
        kind: "decision".to_string(),
        title: format!("decision {index}"),
        content: format!("durable decision {index} {}", "context ".repeat(120)),
        confidence: Some(0.9),
        embedding,
        dynamics: false,
        ..Default::default()
    }
}

fn plain(id: &str) -> String {
    id.replace(['⟨', '⟩'], "")
}

async fn scalar(exec: &dyn Executor, sql: &str) -> Option<String> {
    let outcome = exec.execute(sql).await.expect("query");
    let rows = ibis_search::rows::normalize_rows(&outcome).unwrap_or_default();
    let row = ibis_search::rows::object_rows(&rows).into_iter().next()?;
    Some(ibis_search::rows::scalar_string(ibis_search::rows::field(
        row, "v",
    )))
}

#[tokio::test]
async fn session_context_budget_tiers_and_access_log() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    for index in 0..10 {
        service
            .add_memory(&ibis_search::ActorContext::LOCAL, &mut memory_params(index))
            .await
            .expect("add memory");
    }

    let all = service
        .list_memories(
            &ibis_search::ActorContext::LOCAL,
            MemoryListParams {
                project_name: "repo:⟨golden⟩".to_string(),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("list memories");
    let full_tokens: usize = all.iter().map(estimate_memory_tokens).sum();

    let session = service
        .load_session_context(
            &ibis_search::ActorContext::LOCAL,
            "repo:⟨golden⟩",
            "",
            "",
            "s1",
        )
        .await
        .expect("session context");
    assert_eq!(session.session_id, "s1");
    assert_eq!(session.top_memories.len(), 1, "the budget keeps the head");
    assert_eq!(session.decisions.len(), 1);
    let budget = session.budget.expect("enforce budget block");
    assert!(budget.truncated);
    assert_eq!(budget.omitted_count, 9);
    assert!(budget.tokens > 0);
    let tiers = session.tiers.expect("enforce tiers block");
    assert_eq!(tiers.medium, 1);
    assert_eq!(tiers.fast, 0);
    assert_eq!(tiers.slow, 0);
    assert!(
        budget.tokens * 100 <= full_tokens * 85,
        "session savings below 15%: {} of {}",
        budget.tokens,
        full_tokens
    );
    assert!(
        !service.buffer.is_empty().await,
        "the session_id must feed the access-log buffer"
    );

    // Additive search fields: strip vs keep the dynamics block.
    let stripped = service
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                project_name: "repo:⟨golden⟩".to_string(),
                query: "durable decision".to_string(),
                limit: 5,
                session_key: "s2".to_string(),
                include_dynamics: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("search stripped");
    assert!(!stripped.is_empty());
    assert!(stripped.iter().all(|memory| memory.dynamics.is_none()));
    assert!(stripped.iter().all(|memory| memory.memory_tier.is_empty()));

    let kept = service
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                project_name: "repo:⟨golden⟩".to_string(),
                query: "durable decision".to_string(),
                limit: 5,
                session_key: "s2".to_string(),
                include_dynamics: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("search kept");
    assert!(kept[0].dynamics.is_some());
    assert_eq!(kept[0].memory_tier, "medium");
    assert_eq!(kept[0].pinned, Some(false));

    // Tier filter: all rows are medium decisions.
    let fast = service
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                project_name: "repo:⟨golden⟩".to_string(),
                query: "durable decision".to_string(),
                tiers: vec!["fast".to_string()],
                ..Default::default()
            },
        )
        .await
        .expect("fast filter");
    assert!(fast.is_empty());
    let medium = service
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                project_name: "repo:⟨golden⟩".to_string(),
                query: "durable decision".to_string(),
                tiers: vec!["medium".to_string()],
                ..Default::default()
            },
        )
        .await
        .expect("medium filter");
    assert!(!medium.is_empty());

    // Materialized-weight floor: the default weight is 1.0.
    let heavy = service
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                project_name: "repo:⟨golden⟩".to_string(),
                query: "durable decision".to_string(),
                min_weight: Some(1.5),
                ..Default::default()
            },
        )
        .await
        .expect("min_weight filter");
    assert!(heavy.is_empty());
    let normal = service
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                project_name: "repo:⟨golden⟩".to_string(),
                query: "durable decision".to_string(),
                min_weight: Some(0.5),
                ..Default::default()
            },
        )
        .await
        .expect("min_weight pass");
    assert!(!normal.is_empty());

    // Browse tier filter mirrors the search filter.
    let browse_fast = service
        .list_memories(
            &ibis_search::ActorContext::LOCAL,
            MemoryListParams {
                project_name: "repo:⟨golden⟩".to_string(),
                tiers: vec!["fast".to_string()],
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("browse fast");
    assert!(browse_fast.is_empty());
    let browse_medium = service
        .list_memories(
            &ibis_search::ActorContext::LOCAL,
            MemoryListParams {
                project_name: "repo:⟨golden⟩".to_string(),
                tiers: vec!["medium".to_string()],
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("browse medium");
    assert!(!browse_medium.is_empty());

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn memory_expand_caps_the_main_body() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service_with_expand_cap(exec.clone(), 4_000);
    let mut huge = memory_params(0);
    huge.content = format!("HEAD{}TAIL", "context ".repeat(14_000));
    let huge_id = service
        .add_memory(&ibis_search::ActorContext::LOCAL, &mut huge)
        .await
        .expect("add huge memory");

    let expansion = service
        .memory_expand(&ibis_search::ActorContext::LOCAL, &huge_id, 1, "")
        .await
        .expect("expand huge memory");

    assert!(expansion.main_truncated);
    assert!(expansion.main_original_tokens > 4_000);
    assert!(
        estimate_memory_tokens(&expansion.memory) <= 4_000,
        "main body is {} tokens",
        estimate_memory_tokens(&expansion.memory)
    );
    assert_eq!(plain(&expansion.memory.id), plain(&huge_id));
    assert_eq!(expansion.memory.title, huge.title);
    assert!(expansion.memory.content.starts_with("HEAD"));
    assert!(expansion.memory.content.ends_with("TAIL"));
    assert!(expansion.memory.content.contains("…[truncated]…"));
    assert!(!expansion.truncated);
    assert_eq!(expansion.supersedes_chain.len(), 1);
    assert!(expansion.supersedes_chain[0]
        .content
        .contains("…[truncated]…"));

    let mut small = memory_params(1);
    let small_id = service
        .add_memory(&ibis_search::ActorContext::LOCAL, &mut small)
        .await
        .expect("add small memory");
    let small_expansion = service
        .memory_expand(&ibis_search::ActorContext::LOCAL, &small_id, 1, "")
        .await
        .expect("expand small memory");
    assert!(!small_expansion.main_truncated);
    assert_eq!(small_expansion.main_original_tokens, 0);
    let json = serde_json::to_value(&small_expansion).expect("serialize");
    assert!(json.get("main_truncated").is_none());
    assert!(json.get("main_original_tokens").is_none());

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn export_import_carries_dynamics() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    for index in 0..3 {
        service
            .add_memory(&ibis_search::ActorContext::LOCAL, &mut memory_params(index))
            .await
            .expect("add memory");
    }

    let (items, _) = service
        .memory_export(
            &ibis_search::ActorContext::LOCAL,
            &MemoryExportParams {
                project_name: "repo:⟨golden⟩".to_string(),
                include_dynamics: true,
                ..Default::default()
            },
        )
        .await
        .expect("export");
    assert_eq!(items.len(), 3);
    assert!(items.iter().all(|item| item.memory_tier == "medium"));
    assert!(items
        .iter()
        .all(|item| item.dynamics.as_ref().is_some_and(|d| d.decay_rate == 0.02)));

    let result = service
        .memory_import(
            &ibis_search::ActorContext::LOCAL,
            "repo:⟨imported⟩",
            &items[..2],
            "skip",
            "",
            true,
        )
        .await
        .expect("import");
    assert_eq!(result.imported, 2, "{result:?}");
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT memory_tier AS v FROM memory WHERE project = repo:⟨imported⟩ LIMIT 1;"
        )
        .await
        .as_deref(),
        Some("medium")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT decay_rate AS v FROM memory WHERE project = repo:⟨imported⟩ LIMIT 1;"
        )
        .await
        .as_deref(),
        Some("0.02")
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn old_client_payloads_still_decode() {
    let legacy_session = r#"{"working_state":null,"rules":[],"recent_failures":[],"top_memories":[],"decisions":[],"workstreams":[],"graph_hints":[]}"#;
    let session: ibis_search::memory::session::SessionContext =
        serde_json::from_str(legacy_session).expect("legacy session decode");
    assert!(session.session_id.is_empty());
    assert!(session.tiers.is_none());
    assert!(session.budget.is_none());

    let legacy_memory = r#"{"id":"memory:m1","kind":"decision","content":"x","status":"current","confidence":0.9,"visibility":"team"}"#;
    let memory: ibis_search::memory::Memory =
        serde_json::from_str(legacy_memory).expect("legacy memory decode");
    assert!(memory.pinned.is_none());
    assert!(memory.relevance_weight.is_none());
    assert!(!memory.truncated);
    assert_eq!(memory.omitted_count, 0);
}
