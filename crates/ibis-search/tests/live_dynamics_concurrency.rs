//! Live write-path concurrency (WQ-9 T5.3-R1).
//!
//! The 10k seed at 10 concurrent clients aborted 26–54% of `memory_add`
//! transactions with `failed transaction` because every write touched one
//! shared row. WQ-9 removed the repo-side materialization; WQ-13 B6.1 removes
//! the `has_memory` edge table entirely (ownership is the scalar
//! `memory.project`).
//!
//! These tests pin:
//! - 10 concurrent `add_memory` / `store_rule` calls against one project all
//!   succeed (no write conflict) and every row keeps its scalar ownership;
//! - the reasoning edge/materialization is unchanged (no repo-side hub).
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). Every test creates a private scratch database, runs the
//! SCHEMAFULL DDL and drops it at the end; when the server is unreachable the
//! test skips gracefully unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;

use async_trait::async_trait;

use ibis_ai::{AIProvider, AiError};
use ibis_db::executor::SurrealDbExecutor;
use ibis_db::schema;
use ibis_db::Executor;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::{ActorContext, SearchService};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";

/// Writers per batch and batches per worker. 10 × 10 = 100 concurrent writes
/// is the soak shape (10 MCP sessions, 50 QPS target) at a test-sized scale.
const WORKERS: usize = 10;
const ROUNDS: usize = 10;

// ---------------------------------------------------------------------------
// scratch-DB lifecycle (mirrors live_observations.rs)
// ---------------------------------------------------------------------------

/// Process-wide gate: every test owns a private scratch database, but the
/// shared dev server still runs one transaction manager per namespace and the
/// DDL pass is heavy, so the suite serializes itself.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq9c_{}", uuid::Uuid::new_v4().simple());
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
    Some((Arc::new(exec) as Arc<dyn Executor>, db_name))
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

/// Unique project per test: the repo bootstrap is memoized per process by
/// repo id, so a shared name would skip the ensure on a fresh scratch DB.
fn unique_project(tag: &str) -> String {
    // WQ-13 B6: a repo record id, not a display name.
    format!("repo:⟨wq9c_{tag}_{}⟩", uuid::Uuid::new_v4().simple())
}

/// Deterministic 768-dim embedding (no AI round-trip in the test).
fn c8_vec(text: &str) -> Vec<f32> {
    let bytes = text.as_bytes();
    let mut v = vec![0f32; 768];
    for (i, slot) in v.iter_mut().enumerate() {
        *slot = f32::from(bytes[i % bytes.len()]) / 255.0 - 0.5;
    }
    v
}

#[derive(Default)]
struct TestAi;

#[async_trait]
impl AIProvider for TestAi {
    fn name(&self) -> &str {
        "wq9-concurrency-embedder"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, AiError> {
        Ok(c8_vec(text))
    }

    async fn generate_content(
        &self,
        _contents: &[ibis_ai::Content],
        _config: ibis_ai::types::GenerationConfig,
    ) -> Result<ibis_ai::types::Candidate, AiError> {
        Err(AiError::unsupported("wq9-concurrency", "generate_content"))
    }
}

fn service(exec: &Arc<dyn Executor>) -> SearchService {
    SearchService::new(
        Some(exec.clone()),
        Some(Arc::new(TestAi) as Arc<dyn AIProvider>),
    )
}

fn fact_params(project: &str, tag: &str) -> AddMemoryParams {
    AddMemoryParams {
        project_name: project.to_string(),
        kind: "fact".to_string(),
        title: format!("concurrency {tag}"),
        content: format!("concurrent write {tag} for {project}"),
        visibility: "team".to_string(),
        embedding: vec![0.1; 768],
        ..Default::default()
    }
}

async fn count_rows(exec: &dyn Executor, from_where: &str) -> f64 {
    let sql = format!("SELECT count() AS count FROM {from_where} GROUP ALL;");
    let outcome = exec.execute(&sql).await.expect("count query");
    let values = ibis_search::rows::normalize_rows(&outcome).expect("count rows");
    ibis_search::rows::object_rows(&values)
        .first()
        .map(|row| ibis_search::rows::numeric_float(ibis_search::rows::field(row, "count")))
        .unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// §1 — concurrent memory_add on one project
// ---------------------------------------------------------------------------

/// 10 concurrent clients adding memories to the same project never write a
/// shared row: every call succeeds and each memory keeps its scalar ownership.
#[tokio::test]
async fn concurrent_memory_adds_on_one_project_have_no_conflicts() {
    let _serial = SERIAL.lock().await;
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");

    let svc = Arc::new(service(&exec));
    let project = unique_project("add");

    // One warm-up write bootstraps the repo row (`ensure_repo_row`), exactly
    // like the first add of a daemon process.
    svc.add_memory(&ActorContext::LOCAL, &mut fact_params(&project, "warmup"))
        .await
        .expect("warm-up add");

    let mut futures = Vec::with_capacity(WORKERS * ROUNDS);
    for worker in 0..WORKERS {
        for round in 0..ROUNDS {
            let svc = svc.clone();
            let project = project.clone();
            let tag = format!("{worker}-{round}");
            futures.push(async move {
                let mut params = fact_params(&project, &tag);
                svc.add_memory(&ActorContext::LOCAL, &mut params).await
            });
        }
    }
    let results = futures::future::join_all(futures).await;
    let failures: Vec<String> = results
        .iter()
        .filter_map(|result| result.as_ref().err().map(|e| e.to_string()))
        .collect();
    assert!(
        failures.is_empty(),
        "{} / {} concurrent memory_add calls failed; first: {:?}",
        failures.len(),
        results.len(),
        failures.first()
    );

    let mut ids: Vec<String> = results.into_iter().filter_map(|r| r.ok()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(
        ids.len(),
        WORKERS * ROUNDS,
        "every add returned a unique id"
    );

    let expected = (WORKERS * ROUNDS + 1) as f64;
    // `unique_project` already returns the assigned record id.
    let repo = project.clone();
    assert_eq!(
        count_rows(exec.as_ref(), "memory").await,
        expected,
        "one row per add (no lost writes)"
    );
    assert_eq!(
        count_rows(exec.as_ref(), &format!("memory WHERE project = {repo}")).await,
        expected,
        "every memory keeps its scalar repo ownership"
    );

    // The reasoning writer shares the path: no repo-side materialization hub.
    let reasoning_definition = exec
        .execute("INFO FOR TABLE has_reasoning;")
        .await
        .expect("INFO FOR TABLE has_reasoning");
    let reasoning_definition = format!("{:?}", reasoning_definition.first());
    assert!(
        !reasoning_definition.contains("in ON has_reasoning TYPE record<repo> REFERENCE"),
        "has_reasoning.in must not materialize into repo.has_reasoning_edges: \
         {reasoning_definition}"
    );
    exec.execute(&format!(
        "CREATE reasoning:⟨wq9c_r1⟩ SET question = 'q', outcome = 'o'; \
         RELATE {repo}->has_reasoning->reasoning:⟨wq9c_r1⟩;"
    ))
    .await
    .expect("reasoning relate");
    assert_eq!(
        count_rows(
            exec.as_ref(),
            &format!("{repo} WHERE array::len(has_reasoning_edges) = 0")
        )
        .await,
        1.0,
        "repo.has_reasoning_edges is never written"
    );
    assert_eq!(
        count_rows(
            exec.as_ref(),
            "reasoning:⟨wq9c_r1⟩ WHERE array::len(has_reasoning_edges) = 1"
        )
        .await,
        1.0,
        "the reasoning-side materialization is intact"
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// §3 — rules share the write path
// ---------------------------------------------------------------------------

/// `store_rule` used to `UPSERT repo:<project>` inside its transaction. 10
/// concurrent rule writes on one project must not conflict either.
#[tokio::test]
async fn concurrent_rule_writes_on_one_project_have_no_conflicts() {
    let _serial = SERIAL.lock().await;
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    let svc = Arc::new(service(&exec));
    let project = unique_project("rule");
    let tags = vec!["concurrency".to_string()];

    // Warm-up: bootstrap the repo row.
    svc.store_rule(
        &ActorContext::LOCAL,
        &project,
        "warmup rule",
        "warmup rule content",
        &tags,
        "",
        "",
    )
    .await
    .expect("warm-up rule");

    let mut futures = Vec::with_capacity(WORKERS * ROUNDS);
    for worker in 0..WORKERS {
        for round in 0..ROUNDS {
            let svc = svc.clone();
            let project = project.clone();
            let tags = tags.clone();
            futures.push(async move {
                svc.store_rule(
                    &ActorContext::LOCAL,
                    &project,
                    &format!("rule {worker}-{round}"),
                    &format!("rule content {worker}-{round}"),
                    &tags,
                    "",
                    "",
                )
                .await
            });
        }
    }
    let results = futures::future::join_all(futures).await;
    let failures: Vec<String> = results
        .iter()
        .filter_map(|result| result.as_ref().err().map(|e| e.to_string()))
        .collect();
    assert!(
        failures.is_empty(),
        "{} / {} concurrent store_rule calls failed; first: {:?}",
        failures.len(),
        results.len(),
        failures.first()
    );
    assert_eq!(
        count_rows(exec.as_ref(), "memory WHERE kind = 'rule'").await,
        (WORKERS * ROUNDS + 1) as f64,
        "one rule row per write"
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}
