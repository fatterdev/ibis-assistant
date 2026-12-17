//! Live session capture (WQ-12 `T0.2`): one redacted `session_delta`
//! observation, replay returns the same row (`capture_hash` idempotency), and
//! the stored details keep the capture metadata.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). The test creates its own scratch database at `DIM = 8` and
//! drops it at the end. When the server is unreachable the test skips unless
//! `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError};
use ibis_core::config::MemoryCaptureConfig;
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_db::value::ToSql;
use ibis_search::memory::capture::{SessionCaptureParams, SESSION_DELTA_CAPTURE};
use ibis_search::memory::capture_policy::CapturePolicy;
use ibis_search::rows;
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
    let db_name = format!("wq12t02_{}", uuid::Uuid::new_v4().simple());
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

fn params() -> SessionCaptureParams {
    SessionCaptureParams {
        project_name: "repo:⟨wq12live⟩".to_string(),
        harness: "synthetic".to_string(),
        session_id: "sess-live".to_string(),
        turn_id: "3".to_string(),
        digest: "SESSION: sess-live\nHARNESS: synthetic\nOPENAI_API_KEY=sk-1234567890abcdefghijkl\nuser: keep this decision".to_string(),
        files_touched: vec!["src/lib.rs".to_string()],
        tool_events: vec!["file_edit".to_string(), "test_run".to_string()],
        completed: true,
        source: "tool".to_string(),
        owner: String::new(),
        visibility: "team".to_string(),
        commit: String::new(),
        branch: String::new(),
        close_session: false,
    }
}

#[tokio::test]
async fn session_capture_is_idempotent_and_redacted() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let mut service = SearchService::new(Some(exec.clone()), Some(Arc::new(FixedEmbedding)));
    service.capture = CapturePolicy::from_config(&MemoryCaptureConfig {
        mode: "hybrid".to_string(),
        ..Default::default()
    });

    let first = service
        .capture_session_delta(&ibis_search::ActorContext::LOCAL, &params())
        .await
        .expect("first capture");
    assert!(!first.duplicate, "first capture must create");
    assert!(!first.disabled);
    assert!(first.redactions > 0, "the fake key must be redacted");
    assert_eq!(first.capture_hash.len(), 64);

    let replay = service
        .capture_session_delta(&ibis_search::ActorContext::LOCAL, &params())
        .await
        .expect("replay");
    assert!(replay.duplicate, "replay must hit the capture_hash");
    assert_eq!(replay.id, first.id, "replay returns the existing row");

    let outcome = exec
        .execute(&format!(
            "SELECT id, content, details FROM memory WHERE details.capture = '{SESSION_DELTA_CAPTURE}';"
        ))
        .await
        .expect("query captures");
    let rows = rows::normalize_rows(&outcome).expect("rows");
    let objects = rows::object_rows(&rows);
    assert_eq!(objects.len(), 1, "exactly one row after a replay");

    let content = rows::scalar_string(rows::field(objects[0], "content"));
    assert!(content.contains("[REDACTED:api_key]"), "{content}");
    assert!(!content.contains("sk-1234567890abcdefghijkl"), "{content}");

    let details = rows::field(objects[0], "details");
    let details_text = details.to_sql();
    assert!(details_text.contains("session_delta"), "{details_text}");
    assert!(details_text.contains(&first.capture_hash), "{details_text}");
    assert!(details_text.contains("synthetic"), "{details_text}");

    drop_scratch(exec.as_ref(), &db_name).await;
}
