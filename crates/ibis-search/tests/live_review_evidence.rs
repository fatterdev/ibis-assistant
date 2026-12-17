//! Live review evidence (WQ-12 F5): `memory_review accept` and
//! `memory_promote` append the human reference to the structured
//! `details.evidence` / `details.evidence_json` arrays, once, deduped and
//! redacted, while keeping `details.review_evidence` for compatibility.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). The test creates its own scratch namespace/database at
//! `DIM = 8` and drops it at the end. When the server is unreachable the test
//! skips unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::memory::{MemoryPromoteParams, ReviewAction};
use ibis_search::search::SearchService;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const DIM: usize = 8;
const EMBEDDING: &str = "[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]";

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

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let id = uuid::Uuid::new_v4().simple().to_string();
    let ns = format!("wq12_f5_ns_{id}");
    let db_name = format!("wq12_f5_db_{id}");
    let exec = match SurrealDbExecutor::connect(&url, &ns, &db_name, "root", "root").await {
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
    Some((exec, ns, db_name))
}

async fn drop_scratch(exec: &dyn Executor, ns: &str, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
    let _ = exec
        .execute(&format!("REMOVE NAMESPACE IF EXISTS {ns};"))
        .await;
}

async fn scalar(exec: &dyn Executor, id: &str, projection: &str) -> String {
    let sql = format!("SELECT {projection} AS value FROM {id};");
    let outcome = exec.execute(&sql).await.expect("select review field");
    let values = ibis_search::rows::normalize_rows(&outcome).expect("review rows");
    ibis_search::rows::object_rows(&values)
        .first()
        .map(|row| ibis_search::rows::scalar_string(ibis_search::rows::field(row, "value")))
        .unwrap_or_default()
}

async fn strings(exec: &dyn Executor, id: &str, projection: &str) -> Vec<String> {
    let sql = format!("SELECT {projection} AS value FROM {id};");
    let outcome = exec.execute(&sql).await.expect("select review list");
    let values = ibis_search::rows::normalize_rows(&outcome).expect("review rows");
    ibis_search::rows::object_rows(&values)
        .first()
        .map(|row| ibis_search::rows::string_slice(ibis_search::rows::field(row, "value")))
        .unwrap_or_default()
}

async fn structured_evidence(exec: &dyn Executor, id: &str) -> Vec<serde_json::Value> {
    let raw = scalar(exec, id, "details.evidence_json").await;
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).expect("evidence_json must stay a JSON string");
    parsed
        .as_array()
        .cloned()
        .expect("evidence_json must decode to an array")
}

#[tokio::test]
async fn review_and_promote_append_structured_evidence_once() {
    let Some((exec, ns, db_name)) = connect_scratch().await else {
        return;
    };
    exec.execute(&format!(
        "CREATE memory:mem_accept SET kind = 'decision', \
         title = 'Keep human evidence in the structured arrays', \
         content = 'A review accept appends the human reference to both evidence forms.', \
         status = 'current', confidence = 0.9, visibility = 'team', owner = 'unknown', \
         embedding = {EMBEDDING}, \
         details = {{ review: 'pending', \
                     evidence: ['test: existing evidence'], \
                     evidence_json: '[{{\"kind\":\"test\",\"ref\":\"existing evidence\",\"excerpt\":\"\"}}]' }}, \
         created_at = time::now(), updated_at = time::now();"
    ))
    .await
    .expect("create the pending review memory");
    exec.execute(&format!(
        "CREATE memory:mem_promote SET kind = 'decision', \
         title = 'Promotion appends structured evidence', \
         content = 'Promotion uses the same structured evidence writer as review.', \
         status = 'current', confidence = 0.9, visibility = 'team', owner = 'unknown', \
         embedding = {EMBEDDING}, \
         details = {{ review: 'pending', \
                     evidence: ['test: existing evidence'], \
                     evidence_json: '[{{\"kind\":\"test\",\"ref\":\"existing evidence\",\"excerpt\":\"\"}}]' }}, \
         created_at = time::now(), updated_at = time::now();"
    ))
    .await
    .expect("create the pending promotion memory");

    let svc = SearchService::new(Some(exec.clone()), Some(Arc::new(FixedEmbedding)));

    let first = svc
        .review_memory(
            &ibis_search::ActorContext::LOCAL,
            "memory:mem_accept",
            ReviewAction::Accept,
            "checked against the ADR",
            "docs/adr/0007.md",
            None,
            "alice",
        )
        .await
        .expect("accept with evidence");
    assert!(first.changed);
    assert_eq!(first.evidence_count, 2);

    let flat = strings(exec.as_ref(), "memory:mem_accept", "details.evidence").await;
    assert_eq!(flat.len(), 2, "{flat:?}");
    assert_eq!(flat[1], "human:docs/adr/0007.md");
    let structured = structured_evidence(exec.as_ref(), "memory:mem_accept").await;
    assert_eq!(structured.len(), 2, "{structured:?}");
    assert_eq!(structured[1]["kind"], "human");
    assert_eq!(structured[1]["ref"], "docs/adr/0007.md");
    assert!(
        structured[1]["at"]
            .as_str()
            .is_some_and(|at| !at.is_empty()),
        "the human entry records the review timestamp: {structured:?}"
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "memory:mem_accept",
            "details.review_evidence"
        )
        .await,
        "docs/adr/0007.md",
        "review_evidence stays the last human reference"
    );
    assert_eq!(
        scalar(exec.as_ref(), "memory:mem_accept", "details.reviewed_by").await,
        "alice"
    );
    assert!(
        !scalar(exec.as_ref(), "memory:mem_accept", "details.reviewed_at")
            .await
            .is_empty()
    );
    assert_eq!(
        scalar(exec.as_ref(), "memory:mem_accept", "details.review_note").await,
        "checked against the ADR"
    );

    // Replay: the same reference is a no-op and the arrays do not grow.
    let replay = svc
        .review_memory(
            &ibis_search::ActorContext::LOCAL,
            "memory:mem_accept",
            ReviewAction::Accept,
            "",
            "docs/adr/0007.md",
            None,
            "alice",
        )
        .await
        .expect("idempotent accept");
    assert!(!replay.changed);
    assert_eq!(replay.evidence_count, 2);
    assert_eq!(
        strings(exec.as_ref(), "memory:mem_accept", "details.evidence").await,
        flat,
        "a replay must not grow details.evidence"
    );
    assert_eq!(
        structured_evidence(exec.as_ref(), "memory:mem_accept").await,
        structured,
        "a replay must not grow details.evidence_json"
    );

    // A different reference on a later accept appends exactly once.
    let later = svc
        .review_memory(
            &ibis_search::ActorContext::LOCAL,
            "memory:mem_accept",
            ReviewAction::Accept,
            "",
            "test: live_review_evidence",
            None,
            "alice",
        )
        .await
        .expect("later accept");
    assert!(later.changed);
    assert_eq!(later.evidence_count, 3);
    let flat = strings(exec.as_ref(), "memory:mem_accept", "details.evidence").await;
    assert_eq!(flat.len(), 3, "{flat:?}");
    assert_eq!(flat[2], "human:test: live_review_evidence");
    assert_eq!(
        structured_evidence(exec.as_ref(), "memory:mem_accept")
            .await
            .len(),
        3
    );

    // Human evidence is untrusted input: the recognized token never reaches
    // either stored form.
    let secret = "sk-proj-1234567890abcdefghijklmnop";
    let secret_accept = svc
        .review_memory(
            &ibis_search::ActorContext::LOCAL,
            "memory:mem_accept",
            ReviewAction::Accept,
            "",
            secret,
            None,
            "alice",
        )
        .await
        .expect("accept with a secret");
    assert!(secret_accept.changed);
    assert_eq!(secret_accept.evidence_count, 4);
    let flat = strings(exec.as_ref(), "memory:mem_accept", "details.evidence").await;
    assert_eq!(flat.len(), 4, "{flat:?}");
    assert!(
        flat.iter()
            .all(|entry| !entry.contains("1234567890abcdefghijklmnop")),
        "the secret must not reach details.evidence: {flat:?}"
    );
    assert!(
        flat.iter().any(|entry| entry.contains("[REDACTED")),
        "the redaction marker is stored: {flat:?}"
    );
    let raw = scalar(exec.as_ref(), "memory:mem_accept", "details.evidence_json").await;
    assert!(
        !raw.contains("1234567890abcdefghijklmnop"),
        "the secret must not reach details.evidence_json: {raw}"
    );
    assert!(raw.contains("[REDACTED"), "{raw}");

    // Promotion goes through the same writer and reports the post-write count.
    let promoted = svc
        .promote_memory(
            &ibis_search::ActorContext::LOCAL,
            MemoryPromoteParams {
                id: "memory:mem_promote".to_string(),
                confidence: Some(0.8),
                evidence: "test: promoted_evidence".to_string(),
                actor: "alice".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("promotion with evidence");
    assert!(promoted.changed);
    assert_eq!(promoted.evidence_count, 2);
    let flat = strings(exec.as_ref(), "memory:mem_promote", "details.evidence").await;
    assert_eq!(flat.len(), 2, "{flat:?}");
    assert_eq!(flat[1], "human:test: promoted_evidence");
    let structured = structured_evidence(exec.as_ref(), "memory:mem_promote").await;
    assert_eq!(structured.len(), 2, "{structured:?}");
    assert_eq!(structured[1]["ref"], "test: promoted_evidence");

    let promote_replay = svc
        .promote_memory(
            &ibis_search::ActorContext::LOCAL,
            MemoryPromoteParams {
                id: "memory:mem_promote".to_string(),
                confidence: Some(0.8),
                evidence: "test: promoted_evidence".to_string(),
                actor: "alice".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("idempotent promotion");
    assert!(!promote_replay.changed);
    assert_eq!(promote_replay.evidence_count, 2);
    assert_eq!(
        strings(exec.as_ref(), "memory:mem_promote", "details.evidence").await,
        flat,
        "a promotion replay must not grow details.evidence"
    );
    assert_eq!(
        structured_evidence(exec.as_ref(), "memory:mem_promote").await,
        structured,
        "a promotion replay must not grow details.evidence_json"
    );

    // Accepted row + a NEW reference: the append goes through the review
    // writer, the arrays grow exactly once, and confidence stays untouched.
    let promoted_second = svc
        .promote_memory(
            &ibis_search::ActorContext::LOCAL,
            MemoryPromoteParams {
                id: "memory:mem_promote".to_string(),
                // Ignored on the accepted path: the stored 0.8 must survive.
                confidence: Some(0.99),
                reason: "second reference added".to_string(),
                evidence: "test: promoted_evidence_2".to_string(),
                actor: "alice".to_string(),
            },
        )
        .await
        .expect("accepted-row append");
    assert!(promoted_second.changed);
    assert_eq!(promoted_second.confidence, 0.8, "confidence is untouched");
    assert_eq!(promoted_second.evidence_count, 3);
    let flat_second = strings(exec.as_ref(), "memory:mem_promote", "details.evidence").await;
    assert_eq!(flat_second.len(), 3, "{flat_second:?}");
    assert_eq!(flat_second[2], "human:test: promoted_evidence_2");
    let structured_second = structured_evidence(exec.as_ref(), "memory:mem_promote").await;
    assert_eq!(structured_second.len(), 3, "{structured_second:?}");
    assert_eq!(structured_second[2]["ref"], "test: promoted_evidence_2");
    assert_eq!(
        scalar(
            exec.as_ref(),
            "memory:mem_promote",
            "details.review_evidence"
        )
        .await,
        "test: promoted_evidence_2"
    );
    assert_eq!(
        scalar(exec.as_ref(), "memory:mem_promote", "details.review_note").await,
        "second reference added"
    );

    let second_replay = svc
        .promote_memory(
            &ibis_search::ActorContext::LOCAL,
            MemoryPromoteParams {
                id: "memory:mem_promote".to_string(),
                reason: "second reference added".to_string(),
                evidence: "test: promoted_evidence_2".to_string(),
                actor: "alice".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("accepted-row replay");
    assert!(!second_replay.changed);
    assert_eq!(second_replay.evidence_count, 3);
    assert_eq!(
        strings(exec.as_ref(), "memory:mem_promote", "details.evidence").await,
        flat_second,
        "the second replay must not grow details.evidence"
    );
    assert_eq!(
        structured_evidence(exec.as_ref(), "memory:mem_promote").await,
        structured_second,
        "the second replay must not grow details.evidence_json"
    );

    drop_scratch(exec.as_ref(), &ns, &db_name).await;
}
