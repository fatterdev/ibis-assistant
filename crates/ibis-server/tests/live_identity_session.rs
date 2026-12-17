//! WQ-13 B2 live acceptance: first-class sessions bind once.
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server fails instead of skipping.
//!
//! Covered: first capture creates one `session:<ulid>` row; a second capture
//! and a replay reuse it; two commits produce two capture commits on one
//! session; two harnesses reusing one external id get two rows; the read path
//! resolves the external id and tags `memory_access.session_key` with the
//! internal id; an explicit close sets `ended_at` once; `capture_observation`
//! binds through the same row.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError};
use ibis_core::config::{MemoryCaptureConfig, MemoryDynamicsConfig};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_db::value::{Object, Value};
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::capture::{
    CaptureObservationParams, SessionCaptureParams, SESSION_DELTA_CAPTURE,
};
use ibis_search::memory::capture_policy::CapturePolicy;
use ibis_search::memory::dynamics::DynamicsSettings;
use ibis_search::rows;
use ibis_search::search::SearchService;
use ibis_search::ActorContext;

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
    let db_name = format!("identity_session_live_{}", uuid::Uuid::new_v4().simple());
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

async fn cleanup(exec: &Arc<dyn Executor>, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn service(exec: Arc<dyn Executor>) -> SearchService {
    let mut service = SearchService::new(Some(exec), Some(Arc::new(FixedEmbedding)));
    service.capture = CapturePolicy::from_config(&MemoryCaptureConfig {
        mode: "hybrid".to_string(),
        ..Default::default()
    });
    service.dynamics = DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: "enforce".to_string(),
        ..Default::default()
    });
    service
}

fn digest(session: &str, harness: &str, head: &str, base_head: &str, body: &str) -> String {
    format!(
        "SESSION: {session}\n\
         HARNESS: {harness}\n\
         COMPLETED: true\n\
         REPO: {{\"available\":true,\"coverage\":\"git\",\"branch\":\"main\",\"head\":\"{head}\",\"base_head\":\"{base_head}\",\"paths\":[\"src/lib.rs\"],\"commits\":[],\"dirty\":false,\"truncated\":false,\"note\":\"\"}}\n\
         ---\n\
         [user] {body}\n"
    )
}

fn capture_params(
    project: &str,
    harness: &str,
    session: &str,
    turn: &str,
    digest: String,
) -> SessionCaptureParams {
    SessionCaptureParams {
        project_name: project.to_string(),
        harness: harness.to_string(),
        session_id: session.to_string(),
        turn_id: turn.to_string(),
        digest,
        files_touched: vec!["src/lib.rs".to_string()],
        tool_events: vec!["file_edit".to_string()],
        completed: true,
        source: "tool".to_string(),
        owner: "alice".to_string(),
        visibility: "team".to_string(),
        commit: String::new(),
        branch: String::new(),
        close_session: false,
    }
}

async fn query(exec: &Arc<dyn Executor>, sql: &str) -> Vec<Object> {
    let outcome = exec.execute(sql).await.expect("query");
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&rows).into_iter().cloned().collect()
}

fn text(row: &Object, key: &str) -> String {
    rows::scalar_string(rows::field(row, key))
}

fn oid(seed: char) -> String {
    seed.to_string().repeat(40)
}

#[tokio::test]
async fn session_binds_once_carries_commits_and_resolves_on_read() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    let repo = ibis_db::ids::new_repo_id();
    let h1 = oid('a');
    let h2 = oid('b');
    let h3 = oid('c');

    // First capture: the row is minted with the first capture's commit.
    let first = service
        .capture_session_delta(
            &ActorContext::LOCAL,
            &capture_params(
                &repo,
                "synthetic",
                "sess-live",
                "1",
                digest("sess-live", "synthetic", &h1, &h1, "first"),
            ),
        )
        .await
        .expect("first capture");
    assert!(!first.duplicate);
    let sessions = query(
        &exec,
        &format!(
            "SELECT id, external_id, harness, branch, start_commit, ended_at \
             FROM session WHERE repo = {repo};"
        ),
    )
    .await;
    assert_eq!(sessions.len(), 1, "one row per conversation");
    let session_id = ibis_db::ids::format_record_id(
        "session",
        &rows::record_id(rows::field(&sessions[0], "id")),
    );
    assert!(ibis_db::ids::is_session_id(&session_id), "{session_id}");
    assert_eq!(text(&sessions[0], "external_id"), "sess-live");
    assert_eq!(text(&sessions[0], "harness"), "synthetic");
    assert_eq!(text(&sessions[0], "branch"), "main");
    assert_eq!(text(&sessions[0], "start_commit"), h1);
    assert!(
        matches!(rows::field(&sessions[0], "ended_at"), Value::None),
        "an open session has no ended_at"
    );

    // Second capture with a new HEAD reuses the row; the start commit stays.
    let second = service
        .capture_session_delta(
            &ActorContext::LOCAL,
            &capture_params(
                &repo,
                "synthetic",
                "sess-live",
                "2",
                digest("sess-live", "synthetic", &h2, &h1, "second"),
            ),
        )
        .await
        .expect("second capture");
    assert!(!second.duplicate);
    let sessions = query(
        &exec,
        &format!("SELECT start_commit FROM session WHERE repo = {repo};"),
    )
    .await;
    assert_eq!(sessions.len(), 1, "a commit never opens a new session");
    assert_eq!(text(&sessions[0], "start_commit"), h1);

    // Two captures carry their own commit and the same internal session id.
    let memories = query(
        &exec,
        &format!(
            "SELECT provenance.session AS session, session_commit \
             FROM memory WHERE project = {repo} AND details.capture = '{SESSION_DELTA_CAPTURE}' \
             ORDER BY created_at;"
        ),
    )
    .await;
    assert_eq!(memories.len(), 2);
    assert_eq!(text(&memories[0], "session"), session_id);
    assert_eq!(text(&memories[1], "session"), session_id);
    assert_eq!(text(&memories[0], "session_commit"), h1);
    assert_eq!(text(&memories[1], "session_commit"), h2);

    // Replay of the first capture: duplicate, no second row, no second session.
    let replay = service
        .capture_session_delta(
            &ActorContext::LOCAL,
            &capture_params(
                &repo,
                "synthetic",
                "sess-live",
                "1",
                digest("sess-live", "synthetic", &h1, &h1, "first"),
            ),
        )
        .await
        .expect("replay");
    assert!(replay.duplicate);
    let sessions = query(
        &exec,
        &format!("SELECT id FROM session WHERE repo = {repo};"),
    )
    .await;
    assert_eq!(sessions.len(), 1, "a replay must not mint a session");
    let memories = query(
        &exec,
        &format!(
            "SELECT id FROM memory WHERE project = {repo} AND details.capture = '{SESSION_DELTA_CAPTURE}';"
        ),
    )
    .await;
    assert_eq!(
        memories.len(),
        2,
        "a replay must not create a second memory"
    );

    // The read path resolves the external id and tags the access log with the
    // internal id. A durable decision gives the semantic search one hit.
    service
        .add_memory(
            &ActorContext::LOCAL,
            &mut AddMemoryParams {
                project_name: repo.clone(),
                kind: "decision".to_string(),
                title: "session read path".to_string(),
                content: "durable decision for the session access log".to_string(),
                embedding: vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
                ..Default::default()
            },
        )
        .await
        .expect("decision memory");
    let context = service
        .load_session_context(&ActorContext::LOCAL, &repo, "", "alice", "sess-live")
        .await
        .expect("session context");
    assert_eq!(
        context.session_id, session_id,
        "the read path echoes the internal id"
    );
    service
        .buffer
        .flush(exec.as_ref(), DIM)
        .await
        .expect("flush access buffer");
    let access = query(
        &exec,
        &format!("SELECT session_key FROM memory_access WHERE session_key = '{session_id}';"),
    )
    .await;
    assert!(
        !access.is_empty(),
        "memory_access.session_key must reference the session row"
    );

    // A second harness reusing the external id gets its own row, never a
    // shared one; the read path then refuses to guess between the two.
    let other = service
        .capture_session_delta(
            &ActorContext::LOCAL,
            &capture_params(
                &repo,
                "opencode",
                "sess-live",
                "3",
                digest("sess-live", "opencode", &h3, &h1, "third"),
            ),
        )
        .await
        .expect("second harness");
    assert!(!other.duplicate);
    let sessions = query(
        &exec,
        &format!("SELECT id, harness FROM session WHERE repo = {repo} ORDER BY harness;"),
    )
    .await;
    assert_eq!(sessions.len(), 2, "two harnesses, two rows");
    assert_ne!(
        ibis_db::ids::format_record_id(
            "session",
            &rows::record_id(rows::field(&sessions[0], "id"))
        ),
        session_id,
        "the second harness must not reuse the first row"
    );
    let ambiguous = service
        .load_session_context(&ActorContext::LOCAL, &repo, "", "alice", "sess-live")
        .await
        .expect("ambiguous session context");
    assert_eq!(
        ambiguous.session_id, "sess-live",
        "an ambiguous external id keeps the caller's key"
    );

    // Explicit close: set once, idempotent, and never on an ordinary stop.
    assert!(
        service
            .close_session(&repo, "sess-live", "synthetic")
            .await
            .expect("close synthetic"),
        "the open row closes"
    );
    assert!(
        !service
            .close_session(&repo, "sess-live", "synthetic")
            .await
            .expect("close again"),
        "an already closed row is idempotent"
    );
    let ended = query(
        &exec,
        &format!("SELECT harness, ended_at FROM session WHERE repo = {repo} ORDER BY harness;"),
    )
    .await;
    assert!(
        matches!(rows::field(&ended[0], "ended_at"), Value::None),
        "closing one harness must not close the other"
    );
    assert!(
        !matches!(rows::field(&ended[1], "ended_at"), Value::None),
        "synthetic was closed explicitly"
    );
    assert!(
        service
            .close_session(&repo, "sess-live", "opencode")
            .await
            .expect("close opencode"),
        "the second harness closes independently"
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn capture_observation_binds_the_same_session_row() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    let repo = ibis_db::ids::new_repo_id();
    let h1 = oid('d');
    let h2 = oid('e');

    for (turn, commit, harness) in [
        ("1", &h1, "cursor"),
        ("2", &h2, "cursor"),
        // The CLI text path cannot send a harness yet: the unknown placeholder
        // must adopt the existing row, never split the conversation.
        ("3", &h2, ""),
    ] {
        service
            .capture_observation(
                &ActorContext::LOCAL,
                &CaptureObservationParams {
                    project_name: repo.clone(),
                    text: format!("observation {turn}"),
                    source: "agent".to_string(),
                    session_id: "obs-sess".to_string(),
                    harness: harness.to_string(),
                    commit: commit.clone(),
                    branch: "main".to_string(),
                    owner: "alice".to_string(),
                    ..Default::default()
                },
            )
            .await
            .expect("capture observation");
    }

    let sessions = query(
        &exec,
        &format!("SELECT id, harness, start_commit FROM session WHERE repo = {repo};"),
    )
    .await;
    assert_eq!(sessions.len(), 1, "both captures share one conversation");
    let session_id = ibis_db::ids::format_record_id(
        "session",
        &rows::record_id(rows::field(&sessions[0], "id")),
    );
    assert!(ibis_db::ids::is_session_id(&session_id));
    assert_eq!(text(&sessions[0], "harness"), "cursor");
    assert_eq!(text(&sessions[0], "start_commit"), h1);

    let memories = query(
        &exec,
        &format!(
            "SELECT provenance.session AS session, session_commit FROM memory \
             WHERE project = {repo} ORDER BY created_at;"
        ),
    )
    .await;
    assert_eq!(memories.len(), 3);
    for memory in &memories {
        assert_eq!(
            text(memory, "session"),
            session_id,
            "the unknown harness adopts the same row"
        );
    }
    assert_eq!(text(&memories[0], "session_commit"), h1);
    assert_eq!(text(&memories[1], "session_commit"), h2);
    assert_eq!(text(&memories[2], "session_commit"), h2);

    cleanup(&exec, &db_name).await;
}
