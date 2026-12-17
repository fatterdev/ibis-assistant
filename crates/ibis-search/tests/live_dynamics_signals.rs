//! WQ-9 T2.1 live evidence: hierarchical cluster anchors from the graph.
//!
//! Run against SurrealDB 4.0.0:
//! ```text
//! $env:IBIS_SPIKE_SURREAL_URL='ws://127.0.0.1:38000'
//! $env:IBIS_LIVE_REQUIRED='1'
//! cargo test -p ibis-search --test live_dynamics_signals -- --nocapture --test-threads=1
//! ```

use std::sync::Arc;

use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_search::graph::{load_memory_cluster_hints, resolve_memory_cluster_key};
use ibis_search::memory::dynamics::surprise::{resolve_cluster_key, ClusterEvent, ClusterHints};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq9_t21_{}", uuid::Uuid::new_v4().simple());
    match SurrealDbExecutor::connect(&url, NS, &db_name, "root", "root").await {
        Ok(exec) => {
            let exec = Arc::new(exec) as Arc<dyn Executor>;
            schema::init_schema(exec.as_ref()).await.expect("schema");
            Some((exec, db_name))
        }
        Err(err) => {
            if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("live: SurrealDB not reachable ({err}), skipping");
            None
        }
    }
}

async fn cleanup(exec: &Arc<dyn Executor>, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

async fn seed(exec: &Arc<dyn Executor>) {
    exec.execute(
        "CREATE repo:proj SET label = 'proj'; \
         CREATE workstream:ws SET name = 'auth refactor', status = 'active'; \
         CREATE issue:gh_42 SET provider = 'github', external_key = '42', subject = 'login'; \
         CREATE memory:mem1 SET content = 'decision row', kind = 'decision', status = 'current', \
           visibility = 'team', project = repo:proj, provenance.source_path = 'src/auth.rs'; \
         RELATE memory:mem1->part_of_workstream->workstream:ws; \
         RELATE memory:mem1->derived_from->issue:gh_42;",
    )
    .await
    .expect("seed graph");
}

#[tokio::test]
async fn memory_anchor_prefers_workstream_then_issue_then_dir_then_kind() {
    let Some((db, db_name)) = connect_scratch().await else {
        return;
    };
    seed(&db).await;

    let hints = load_memory_cluster_hints(&db, "memory:mem1")
        .await
        .expect("hints");
    assert_eq!(hints.project, "proj");
    assert_eq!(hints.visibility, "team");
    assert_eq!(hints.workstream.as_deref(), Some("auth refactor"));
    assert_eq!(hints.issue.as_deref(), Some("issue:gh_42"));
    assert_eq!(hints.path.as_deref(), Some("src/auth.rs"));

    let key = resolve_memory_cluster_key(&db, "memory:mem1")
        .await
        .expect("key")
        .expect("anchored");
    assert_eq!(key.anchor_kind, "memory");
    assert_eq!(key.anchor_key, "memory:proj:team:auth_refactor:decision");

    // Workstream edge gone: the issue wins.
    db.execute("DELETE part_of_workstream;")
        .await
        .expect("drop workstream edge");
    let key = resolve_memory_cluster_key(&db, "memory:mem1")
        .await
        .expect("key")
        .expect("anchored");
    assert_eq!(key.anchor_key, "memory:proj:team:gh_42:decision");

    // Issue edge gone: the directory wins.
    db.execute("DELETE derived_from;")
        .await
        .expect("drop issue edge");
    let key = resolve_memory_cluster_key(&db, "memory:mem1")
        .await
        .expect("key")
        .expect("anchored");
    assert_eq!(key.anchor_key, "memory:proj:team:src:decision");

    // No path: the kind is the last resort.
    db.execute("UPDATE memory:mem1 SET provenance.source_path = NONE;")
        .await
        .expect("clear path");
    let key = resolve_memory_cluster_key(&db, "memory:mem1")
        .await
        .expect("key")
        .expect("anchored");
    assert_eq!(key.anchor_key, "memory:proj:team:decision:decision");

    cleanup(&db, &db_name).await;
}

#[tokio::test]
async fn personal_scope_and_unanchored_files() {
    let Some((db, db_name)) = connect_scratch().await else {
        return;
    };
    seed(&db).await;
    db.execute("UPDATE memory:mem1 SET visibility = 'personal', owner = 'fabio';")
        .await
        .expect("personal");

    let key = resolve_memory_cluster_key(&db, "memory:mem1")
        .await
        .expect("key")
        .expect("anchored");
    assert_eq!(key.scope, "personal:fabio");
    assert!(key.anchor_key.starts_with("memory:proj:personal:fabio:"));

    let mut file = ClusterHints {
        project: "proj".to_string(),
        visibility: "team".to_string(),
        path: Some("README.md".to_string()),
        kind: "fact".to_string(),
        ..ClusterHints::default()
    };
    assert!(
        resolve_cluster_key(ClusterEvent::File, &file).is_none(),
        "a bare filename is not anchored"
    );
    file.path = Some("src/lib.rs".to_string());
    let file_key = resolve_cluster_key(ClusterEvent::File, &file).expect("file key");
    assert_eq!(file_key.anchor_kind, "file");
    assert_eq!(file_key.anchor_key, "file:proj:team:src:-");

    cleanup(&db, &db_name).await;
}
