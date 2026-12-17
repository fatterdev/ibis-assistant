//! Live structural invalidation (`T3.4`): signature/body/deleted
//! classification, pinned/slow safety and reflection-task idempotency against
//! SurrealDB 4.0.0.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). The test creates its own scratch database and skips gracefully
//! when the server is unreachable unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;

use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_search::SearchService;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const PROJECT: &str = "struct_live";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t34_{}", uuid::Uuid::new_v4().simple());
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
    schema::init_schema_with_dimension(exec.as_ref(), 8)
        .await
        .expect("init schema at the configured dimension");
    Some((exec, db_name))
}

async fn seed(exec: &dyn Executor) {
    let sql = r#"
        CREATE repo:⟨struct_live⟩ SET label = 'struct_live';

        CREATE source_file:[repo:⟨struct_live⟩, 'changed/file.rs']
            SET path = 'changed/file.rs', rel_path = 'changed/file.rs',
                hash = 'h-changed-new', anchor_hash = 'anchor-changed-new',
                is_head = true, repo_name = 'struct_live';
        CREATE source_file:[repo:⟨struct_live⟩, 'body/file.rs']
            SET path = 'body/file.rs', rel_path = 'body/file.rs',
                hash = 'h-body-new', anchor_hash = 'anchor-body',
                is_head = true, repo_name = 'struct_live';
        CREATE source_file:[repo:⟨struct_live⟩, 'deleted/file.rs']
            SET path = 'deleted/file.rs', rel_path = 'deleted/file.rs',
                hash = 'h-deleted', anchor_hash = 'anchor-deleted',
                is_head = true, repo_name = 'struct_live';
        CREATE source_file:[repo:⟨struct_live⟩, 'pinned/file.rs']
            SET path = 'pinned/file.rs', rel_path = 'pinned/file.rs',
                hash = 'h-pinned', anchor_hash = 'anchor-pinned',
                is_head = true, repo_name = 'struct_live';
        CREATE source_file:[repo:⟨struct_live⟩, 'slow/file.rs']
            SET path = 'slow/file.rs', rel_path = 'slow/file.rs',
                hash = 'h-slow', anchor_hash = 'anchor-slow',
                is_head = true, repo_name = 'struct_live';
        CREATE source_file:[repo:⟨struct_live⟩, 'valid/file.rs']
            SET path = 'valid/file.rs', rel_path = 'valid/file.rs',
                hash = 'h-valid', anchor_hash = 'anchor-valid',
                is_head = true, repo_name = 'struct_live';
        CREATE source_file:[repo:⟨struct_live⟩, 'unknown/file.rs']
            SET path = 'unknown/file.rs', rel_path = 'unknown/file.rs',
                hash = 'h-unknown-new', anchor_hash = 'anchor-unknown-new',
                is_head = true, repo_name = 'struct_live';

        CREATE memory:⟨live_changed⟩ SET kind = 'fact', content = 'signature change',
            status = 'current', visibility = 'team', owner = 'tester',
            project = repo:⟨struct_live⟩, memory_tier = 'medium', pinned = false,
            decay_rate = 0.02, relevance_weight = 1.0, structural_state = 'valid',
            anchor_hash = 'anchor-changed-old',
            provenance = { source_hash: 'h-changed-old', source_path: 'changed/file.rs' },
            created_at = time::now(), updated_at = time::now();
        CREATE memory:⟨live_body⟩ SET kind = 'fact', content = 'body change',
            status = 'current', visibility = 'team', owner = 'tester',
            project = repo:⟨struct_live⟩, memory_tier = 'medium', pinned = false,
            decay_rate = 0.02, relevance_weight = 1.0, structural_state = 'valid',
            anchor_hash = 'anchor-body',
            provenance = { source_hash: 'h-body-old', source_path: 'body/file.rs' },
            created_at = time::now(), updated_at = time::now();
        CREATE memory:⟨live_deleted⟩ SET kind = 'fact', content = 'deleted source',
            status = 'current', visibility = 'team', owner = 'tester',
            project = repo:⟨struct_live⟩, memory_tier = 'medium', pinned = false,
            decay_rate = 0.02, relevance_weight = 1.0, structural_state = 'valid',
            anchor_hash = 'anchor-deleted',
            provenance = { source_hash: 'h-deleted', source_path: 'deleted/file.rs' },
            created_at = time::now(), updated_at = time::now();
        CREATE memory:⟨live_valid⟩ SET kind = 'fact', content = 'still valid',
            status = 'current', visibility = 'team', owner = 'tester',
            project = repo:⟨struct_live⟩, memory_tier = 'medium', pinned = false,
            decay_rate = 0.02, relevance_weight = 1.0, structural_state = 'valid',
            anchor_hash = 'anchor-valid',
            provenance = { source_hash: 'h-valid', source_path: 'valid/file.rs' },
            created_at = time::now(), updated_at = time::now();
        CREATE memory:⟨live_pinned⟩ SET kind = 'rule', content = 'pinned rule',
            status = 'current', visibility = 'team', owner = 'tester',
            project = repo:⟨struct_live⟩, memory_tier = 'slow', pinned = true,
            decay_rate = 0.002, relevance_weight = 1.0, structural_state = 'valid',
            anchor_hash = 'anchor-pinned',
            provenance = { source_hash: 'h-pinned', source_path: 'pinned/file.rs' },
            created_at = time::now(), updated_at = time::now();
        CREATE memory:⟨live_slow⟩ SET kind = 'constraint', content = 'slow constraint',
            status = 'current', visibility = 'team', owner = 'tester',
            project = repo:⟨struct_live⟩, memory_tier = 'slow', pinned = false,
            decay_rate = 0.002, relevance_weight = 1.0, structural_state = 'valid',
            anchor_hash = 'anchor-slow',
            provenance = { source_hash: 'h-slow', source_path: 'slow/file.rs' },
            created_at = time::now(), updated_at = time::now();
        CREATE memory:⟨live_unknown⟩ SET kind = 'fact', content = 'no stored anchor',
            status = 'current', visibility = 'team', owner = 'tester',
            project = repo:⟨struct_live⟩, memory_tier = 'medium', pinned = false,
            decay_rate = 0.02, relevance_weight = 1.0, structural_state = 'valid',
            provenance = { source_hash: 'h-unknown-old', source_path: 'unknown/file.rs' },
            created_at = time::now(), updated_at = time::now();

        RELATE memory:⟨live_changed⟩->derived_from->source_file:[repo:⟨struct_live⟩, 'changed/file.rs'];
        RELATE memory:⟨live_body⟩->derived_from->source_file:[repo:⟨struct_live⟩, 'body/file.rs'];
        RELATE memory:⟨live_deleted⟩->derived_from->source_file:[repo:⟨struct_live⟩, 'deleted/file.rs'];
        RELATE memory:⟨live_valid⟩->derived_from->source_file:[repo:⟨struct_live⟩, 'valid/file.rs'];
        RELATE memory:⟨live_pinned⟩->derived_from->source_file:[repo:⟨struct_live⟩, 'pinned/file.rs'];
        RELATE memory:⟨live_slow⟩->derived_from->source_file:[repo:⟨struct_live⟩, 'slow/file.rs'];
        RELATE memory:⟨live_unknown⟩->derived_from->source_file:[repo:⟨struct_live⟩, 'unknown/file.rs'];

        DELETE source_file:[repo:⟨struct_live⟩, 'deleted/file.rs'];
        DELETE source_file:[repo:⟨struct_live⟩, 'pinned/file.rs'];
        DELETE source_file:[repo:⟨struct_live⟩, 'slow/file.rs'];
    "#;
    exec.smart_query(sql, Vars::new())
        .await
        .expect("seed structural estate");
}

async fn scalar(exec: &dyn Executor, sql: &str) -> Option<String> {
    let outcome = exec.execute(sql).await.expect("query");
    let rows = ibis_search::rows::normalize_rows(&outcome).unwrap_or_default();
    let row = ibis_search::rows::object_rows(&rows).into_iter().next()?;
    let value = ibis_search::rows::field(row, "v");
    Some(ibis_search::rows::scalar_string(value))
}

async fn count(exec: &dyn Executor, sql: &str) -> u64 {
    scalar(exec, sql)
        .await
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
}

fn service(exec: Arc<dyn Executor>) -> SearchService {
    SearchService::new(Some(exec), None)
}

#[tokio::test]
async fn structural_invalidation_classifies_and_is_idempotent() {
    let Some((exec, _db)) = connect_scratch().await else {
        return;
    };
    seed(exec.as_ref()).await;
    let svc = service(exec.clone());

    let first = svc
        .refresh_structural_memories_for_repo("", PROJECT)
        .await
        .expect("first structural pass");
    assert_eq!(first.scanned, 6, "the anchor-less memory is skipped");
    assert_eq!(first.changed, 2, "signature + body");
    assert_eq!(first.deleted, 3, "deleted + pinned + slow");
    assert_eq!(first.restored, 0);
    assert_eq!(first.reflection_queued, 4, "signature + three deletions");

    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT structural_state AS v FROM memory:⟨live_changed⟩;"
        )
        .await
        .as_deref(),
        Some("changed")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT status AS v FROM memory:⟨live_changed⟩;"
        )
        .await
        .as_deref(),
        Some("current"),
        "a signature change keeps the row current (penalty, not amnesia)"
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT structural_state AS v FROM memory:⟨live_body⟩;"
        )
        .await
        .as_deref(),
        Some("changed")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT status AS v FROM memory:⟨live_deleted⟩;"
        )
        .await
        .as_deref(),
        Some("stale")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT structural_state AS v FROM memory:⟨live_deleted⟩;"
        )
        .await
        .as_deref(),
        Some("deleted")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT status AS v FROM memory:⟨live_pinned⟩;"
        )
        .await
        .as_deref(),
        Some("current"),
        "pinned keeps its status"
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT structural_state AS v FROM memory:⟨live_pinned⟩;"
        )
        .await
        .as_deref(),
        Some("deleted")
    );
    assert_eq!(
        scalar(exec.as_ref(), "SELECT status AS v FROM memory:⟨live_slow⟩;")
            .await
            .as_deref(),
        Some("current"),
        "slow keeps its status"
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT structural_state AS v FROM memory:⟨live_valid⟩;"
        )
        .await
        .as_deref(),
        Some("valid")
    );
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT count() AS v FROM task WHERE kind = 'memory_reflect' GROUP ALL;"
        )
        .await
        .as_deref(),
        Some("4")
    );

    let second = svc
        .refresh_structural_memories_for_repo("", PROJECT)
        .await
        .expect("second structural pass");
    assert_eq!(second.changed, 0);
    assert_eq!(second.deleted, 0);
    assert_eq!(second.restored, 0);
    assert_eq!(second.reflection_queued, 0);
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT count() AS v FROM task WHERE kind = 'memory_reflect' GROUP ALL;"
        )
        .await
        .as_deref(),
        Some("4"),
        "no duplicate task on the second run"
    );
}

#[tokio::test]
async fn structural_pass_leaves_decay_access_and_momentum_untouched() {
    let Some((exec, _db)) = connect_scratch().await else {
        return;
    };
    seed(exec.as_ref()).await;
    let svc = service(exec.clone());

    let report = svc
        .refresh_structural_memories_for_repo("", PROJECT)
        .await
        .expect("structural pass");
    assert_eq!(report.scanned, 6, "the anchor-less memory is skipped");
    assert_eq!(report.changed, 2, "signature + body");
    assert_eq!(report.deleted, 3, "deleted + pinned + slow");
    assert_eq!(report.restored, 0);
    assert_eq!(report.reflection_queued, 4, "signature + three deletions");

    // The domain never writes the decay/access/momentum columns.
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM memory WHERE memory_tier = 'medium' AND decay_rate != 0.02 GROUP ALL;"
        )
        .await,
        0,
        "medium decay_rate unchanged"
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM memory WHERE memory_tier = 'slow' AND decay_rate != 0.002 GROUP ALL;"
        )
        .await,
        0,
        "slow decay_rate unchanged"
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM memory WHERE relevance_weight != 1.0 GROUP ALL;"
        )
        .await,
        0,
        "relevance_weight unchanged"
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM memory WHERE momentum_acc != 0.0 GROUP ALL;"
        )
        .await,
        0,
        "momentum_acc untouched"
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM memory WHERE access_count != 0 GROUP ALL;"
        )
        .await,
        0,
        "access_count untouched"
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM memory WHERE last_accessed_at IS NOT NONE GROUP ALL;"
        )
        .await,
        0,
        "last_accessed_at untouched"
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM memory_access GROUP ALL;"
        )
        .await,
        0,
        "no access row is written"
    );

    // The existing memory_reflect envelope is unchanged.
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM task WHERE kind = 'memory_reflect' AND requested_by = 'structural_invalidation' AND project = 'struct_live' GROUP ALL;"
        )
        .await,
        4
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM task WHERE kind = 'memory_reflect' AND params.mode = 'memory_reflect' AND params.cluster_id != NONE GROUP ALL;"
        )
        .await,
        4
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM task WHERE kind = 'memory_reflect' AND params.invariant_id = 'memory:⟨live_changed⟩' GROUP ALL;"
        )
        .await,
        1,
        "one reflection for the signature change"
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM task WHERE kind = 'memory_reflect' AND params.invariant_id = 'memory:⟨live_body⟩' GROUP ALL;"
        )
        .await,
        0,
        "a body change queues none"
    );
    assert_eq!(
        count(
            exec.as_ref(),
            "SELECT count() AS v FROM task WHERE kind = 'memory_reflect' AND params.momentum_acc >= 1.0 GROUP ALL;"
        )
        .await,
        3,
        "deletion reflections keep the 1.0 momentum floor"
    );
}
