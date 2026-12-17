//! Live review queue + promotion (WQ-12 `T1.3`): a pending memory is hidden
//! from the default read paths, appears in `review=pending`, promotes once
//! with evidence, and archives through the human review action.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). The test creates its own scratch database at `DIM = 8` and
//! drops it at the end. When the server is unreachable the test skips unless
//! `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::memory::{
    MemoryListParams, MemoryPromoteParams, MemorySearchParams, ReviewAction,
};
use ibis_search::search::SearchService;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 8;

struct FixedEmbedding;

#[async_trait]
impl AIProvider for FixedEmbedding {
    fn name(&self) -> &str {
        "fixed-embedding"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
        Ok(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8])
    }
}

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq12t13_{}", uuid::Uuid::new_v4().simple());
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
        .expect("init schema at the test dimension");
    Some((exec, db_name))
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

#[tokio::test]
async fn pending_is_hidden_then_promoted_and_archived() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    exec.execute(
        "CREATE memory:mem_live SET kind = 'decision', title = 'Use the daemon topology', \
         content = 'The daemon owns the consolidation loop; the plugin is a bounded fallback.', \
         status = 'current', confidence = 0.9, visibility = 'team', owner = 'unknown', \
         embedding = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8], \
         details = { review: 'pending', evidence: ['test: live review'] }, \
         created_at = time::now(), updated_at = time::now();",
    )
    .await
    .expect("create pending memory");
    // Legacy row without `details`: the default predicate must keep it
    // visible (`details.review = NONE`), not silently filter it out.
    exec.execute(
        "CREATE memory:mem_legacy SET kind = 'fact', title = 'Legacy durable fact', \
         content = 'A fact created before the review marker existed.', \
         status = 'current', confidence = 0.9, visibility = 'team', owner = 'unknown', \
         embedding = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8], \
         created_at = time::now(), updated_at = time::now();",
    )
    .await
    .expect("create legacy memory");

    let svc = SearchService::new(Some(exec.clone()), Some(Arc::new(FixedEmbedding)));

    let default_hits = svc
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                query: "daemon topology".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("default search");
    assert_eq!(
        default_hits.len(),
        1,
        "the legacy row stays visible, the pending row does not: {default_hits:?}"
    );
    assert_eq!(default_hits[0].id, "memory:mem_legacy");

    let queue = svc
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                query: "daemon topology".to_string(),
                review: "pending".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("review queue");
    assert_eq!(queue.len(), 1, "the queue sees the pending row");
    assert_eq!(queue[0].id, "memory:mem_live");

    let listed_default = svc
        .list_memories(
            &ibis_search::ActorContext::LOCAL,
            MemoryListParams::default(),
        )
        .await
        .expect("default browse");
    assert_eq!(listed_default.len(), 1, "pending is hidden from browse");
    assert_eq!(listed_default[0].id, "memory:mem_legacy");
    let listed_queue = svc
        .list_memories(
            &ibis_search::ActorContext::LOCAL,
            MemoryListParams {
                review: "pending".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("queue browse");
    assert_eq!(listed_queue.len(), 1);

    let session = svc
        .load_session_context(&ibis_search::ActorContext::LOCAL, "", "", "", "")
        .await
        .expect("session context");
    assert!(
        session
            .decisions
            .iter()
            .chain(session.top_memories.iter())
            .all(|memory| memory.id != "memory:mem_live"),
        "pending must not reach load_session_context"
    );

    let promoted = svc
        .promote_memory(
            &ibis_search::ActorContext::LOCAL,
            MemoryPromoteParams {
                id: "memory:mem_live".to_string(),
                actor: "alice".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("evidence-backed promotion");
    assert!(promoted.changed);
    assert_eq!(promoted.review, "accepted");
    assert_eq!(promoted.evidence_count, 1);

    let replay = svc
        .promote_memory(
            &ibis_search::ActorContext::LOCAL,
            MemoryPromoteParams {
                id: "memory:mem_live".to_string(),
                actor: "alice".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("idempotent promotion");
    assert!(!replay.changed, "replay is a no-op");

    let visible = svc
        .search_memory(
            &ibis_search::ActorContext::LOCAL,
            MemorySearchParams {
                query: "daemon topology".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("accepted search");
    assert_eq!(visible.len(), 2, "accepted is visible again");

    let archived = svc
        .review_memory(
            &ibis_search::ActorContext::LOCAL,
            "memory:mem_live",
            ReviewAction::Archive,
            "obsolete after the topology decision",
            "",
            None,
            "alice",
        )
        .await
        .expect("archive");
    assert!(archived.changed);
    assert_eq!(archived.status, "archived");
    assert_eq!(archived.review, "rejected");

    let queue_after = svc
        .list_memories(
            &ibis_search::ActorContext::LOCAL,
            MemoryListParams {
                review: "pending".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("queue after archive");
    assert!(queue_after.is_empty(), "archived leaves the queue");

    // A legacy row has no `details` object at all; accepting it must create
    // the review marker instead of failing on a missing field path.
    let legacy_accept = svc
        .review_memory(
            &ibis_search::ActorContext::LOCAL,
            "memory:mem_legacy",
            ReviewAction::Accept,
            "reviewed legacy row",
            "",
            None,
            "alice",
        )
        .await
        .expect("accept legacy row");
    assert!(legacy_accept.changed);
    assert_eq!(legacy_accept.review, "accepted");
    let accepted = svc
        .list_memories(
            &ibis_search::ActorContext::LOCAL,
            MemoryListParams {
                review: "accepted".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("accepted browse");
    assert!(
        accepted
            .iter()
            .any(|memory| memory.id == "memory:mem_legacy"),
        "the accepted marker is visible: {accepted:?}"
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}
