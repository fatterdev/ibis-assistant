//! Live repo-state session capture (WQ-12 `T1.1`): a `REPO:` digest block is
//! normalized into `details.repo_state`, the changed paths/commits become
//! canonical signals, the fast/slow priority is stored, and a `signals`-mode
//! gate miss writes nothing.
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
    let db_name = format!("wq12t11_{}", uuid::Uuid::new_v4().simple());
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

fn repo_block() -> String {
    serde_json::json!({
        "available": true,
        "coverage": "git",
        "root": "C:/devsrc/ibis",
        "branch": "wq12-t11-signals-repo-state",
        "head": "abc1234",
        "base_head": "def5678",
        "dirty": true,
        "files": [" M Cargo.toml", "?? crates/ibis-search/src/memory/capture.rs"],
        "paths": ["Cargo.toml", "crates/ibis-search/src/memory/capture.rs"],
        "commits": ["abc1234 feat(wq12): capture repo state"],
        "diff_stat": " Cargo.toml | 1 +",
        "truncated": false,
        "note": ""
    })
    .to_string()
}

fn params(digest: String, session: &str) -> SessionCaptureParams {
    SessionCaptureParams {
        project_name: "repo:⟨wq12t11⟩".to_string(),
        harness: "synthetic".to_string(),
        session_id: session.to_string(),
        turn_id: "1".to_string(),
        digest,
        files_touched: Vec::new(),
        tool_events: Vec::new(),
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
async fn repo_state_is_stored_and_drives_the_fast_path() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let mut service = SearchService::new(Some(exec.clone()), Some(Arc::new(FixedEmbedding)));
    service.capture = CapturePolicy::from_config(&MemoryCaptureConfig {
        mode: "hybrid".to_string(),
        ..Default::default()
    });
    let digest = format!(
        "SESSION: sess-repo\nEVENTS: -\nTOOL_CALLS: 0\nREPO: {}\n---\n[user] keep this decision",
        repo_block()
    );
    let first = service
        .capture_session_delta(
            &ibis_search::ActorContext::LOCAL,
            &params(digest.clone(), "sess-repo"),
        )
        .await
        .expect("capture");
    assert!(!first.disabled);
    assert!(!first.skipped);
    assert_eq!(first.priority, "fast");
    assert!(
        first.signals.contains(&"commit".to_string()),
        "{:?}",
        first.signals
    );
    assert!(
        first.signals.contains(&"dependency_change".to_string()),
        "{:?}",
        first.signals
    );

    let replay = service
        .capture_session_delta(
            &ibis_search::ActorContext::LOCAL,
            &params(digest, "sess-repo"),
        )
        .await
        .expect("replay");
    assert!(
        replay.duplicate,
        "the repo block is part of the capture hash"
    );
    assert_eq!(replay.id, first.id);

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
    assert!(content.contains("REPO: "), "{content}");
    let details = rows::field(objects[0], "details").to_sql();
    assert!(details.contains("repo_state"), "{details}");
    assert!(details.contains("wq12-t11-signals-repo-state"), "{details}");
    assert!(details.contains("abc1234"), "{details}");
    assert!(details.contains("capture_priority"), "{details}");
    assert!(details.contains("fast"), "{details}");
    assert!(details.contains("commit"), "{details}");

    drop_scratch(exec.as_ref(), &db_name).await;
}

#[tokio::test]
async fn signals_mode_gate_writes_no_row() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let mut service = SearchService::new(Some(exec.clone()), Some(Arc::new(FixedEmbedding)));
    service.capture = CapturePolicy::from_config(&MemoryCaptureConfig {
        mode: "signals".to_string(),
        ..Default::default()
    });
    let outcome = service
        .capture_session_delta(
            &ibis_search::ActorContext::LOCAL,
            &params(
                "SESSION: sess-gate\nEVENTS: -\n[tool:brand_new_tool]".to_string(),
                "sess-gate",
            ),
        )
        .await
        .expect("gated capture");
    assert!(outcome.skipped);
    assert!(outcome.disabled);
    assert_eq!(outcome.priority, "skip");
    let rows = exec
        .execute(&format!(
            "SELECT id FROM memory WHERE details.capture = '{SESSION_DELTA_CAPTURE}';"
        ))
        .await
        .expect("query captures");
    let rows = rows::normalize_rows(&rows).expect("rows");
    assert!(
        rows::object_rows(&rows).is_empty(),
        "the gate writes no row"
    );
    drop_scratch(exec.as_ref(), &db_name).await;
}
