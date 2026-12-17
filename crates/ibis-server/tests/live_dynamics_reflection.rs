//! WQ-9 T2.4 — the ingest hook and the reflection queue on a live store.
//!
//! Proves the acceptance sequence end to end: a high-surprise write wins the
//! cooldown and queues exactly one `memory_reflect` task, a low-surprise write
//! queues none, a second high-surprise write inside the cooldown is gated, and
//! `mode=shadow` computes + logs without a cluster write or a task.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). One scratch database per test, removed at the end. With
//! `IBIS_LIVE_REQUIRED=1` an unreachable server fails instead of skipping.

use std::sync::Arc;

use ibis_core::config::{
    MemoryDynamicsConfig, MemoryDynamicsFastWeightsConfig, MemoryDynamicsSubsystemConfig,
};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_optimization::tasks::TaskPolicy;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::dynamics::ingest::DynamicsEventOutcome;
use ibis_search::memory::dynamics::repo::load_cluster;
use ibis_search::memory::dynamics::DynamicsSettings;
use ibis_search::{ActorContext, SearchService};
use ibis_server::tasks::{enqueue_reflection, DbTaskStore, TaskRunner};
use tokio_util::sync::CancellationToken;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_wq9";
const DIM: usize = 768;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq9t24_{}", uuid::Uuid::new_v4().simple());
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
    let exec: Arc<dyn Executor> = Arc::new(exec);
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    Some((exec, db_name))
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn embedding(axis: usize) -> Vec<f64> {
    let mut values = vec![0.0; DIM];
    values[axis] = 1.0;
    values
}

fn settings(mode: &str) -> DynamicsSettings {
    DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: mode.to_string(),
        ingest: MemoryDynamicsSubsystemConfig { enabled: true },
        fast_weights: MemoryDynamicsFastWeightsConfig {
            // K=1 keeps the residual directional and avoids the T1.3
            // K=16/dim=768 write cliff (open by design for T3.3/T5.3).
            slots: 1,
            ..Default::default()
        },
        ..Default::default()
    })
}

fn params(project: &str, content: &str, embedding: Vec<f64>, dynamics: bool) -> AddMemoryParams {
    AddMemoryParams {
        project_name: project.to_string(),
        kind: "decision".to_string(),
        content: content.to_string(),
        status: "current".to_string(),
        visibility: "team".to_string(),
        confidence: Some(0.8),
        embedding,
        provenance_source_path: "crates/ibis-search/src/lib.rs".to_string(),
        provenance_session: "sess-live".to_string(),
        dynamics,
        ..Default::default()
    }
}

async fn add(
    service: &SearchService,
    project: &str,
    content: &str,
    embedding: Vec<f64>,
    dynamics: bool,
) -> (String, Option<DynamicsEventOutcome>) {
    let mut params = params(project, content, embedding, dynamics);
    service
        .add_memory_with_outcome(&ActorContext::LOCAL, &mut params)
        .await
        .expect("memory write")
}

#[tokio::test]
async fn high_surprise_queues_one_reflection_task_and_shadow_never_writes() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let project = format!("repo:⟨wq9t24_{}⟩", uuid::Uuid::new_v4().simple());
    let mut service = SearchService::new(Some(exec.clone()), None);
    service.dynamics = settings("enforce");
    let tasks = TaskRunner::new(
        Arc::new(DbTaskStore::new(exec.clone())),
        TaskPolicy::default(),
        CancellationToken::new(),
    );

    // 1. Seed: no gate, no reflection.
    let (_, seed) = add(&service, &project, "seed", embedding(0), true).await;
    let seed = seed.expect("dynamics event");
    assert!(!seed.reflection_queued);

    // 2. A slow invariant in the same project/scope, orthogonal to the high
    //    event below: the top-down comparison must match it.
    let (invariant_id, _) = add(&service, &project, "invariant", embedding(2), false).await;
    let invariant_plain = ibis_search::memory::dynamics::repo::plain_record_id(&invariant_id);
    exec.execute(&format!(
        "UPDATE {invariant_id} SET memory_tier = 'slow', kind = 'rule';"
    ))
    .await
    .expect("promote the invariant to slow");

    // 3. Low surprise: close to the seed, no reflection.
    let mut near = embedding(0);
    near[1] = 0.01;
    let (_, low) = add(&service, &project, "near duplicate", near, true).await;
    let low = low.expect("dynamics event");
    assert!(!low.reflection, "a near duplicate must not reflect");
    assert!(!low.reflection_queued);

    // 4. High surprise + top-down conflict: the cooldown claim wins.
    let (_, high) = add(
        &service,
        &project,
        "orthogonal decision",
        embedding(1),
        true,
    )
    .await;
    let high = high.expect("dynamics event");
    assert!(high.reflection, "an orthogonal event must reflect");
    assert!(
        high.reflection_queued,
        "enforce must win the cooldown claim"
    );
    assert_eq!(
        high.invariant_id.as_deref(),
        Some(invariant_plain.as_str()),
        "the orthogonal slow invariant must be the top-down match"
    );
    // WQ-9 T3.3: the enforce path buffers the cluster write; the flush is the
    // single UPSERT per cluster (the T2.4 test now drains it explicitly).
    let report = service
        .buffer
        .flush(exec.as_ref(), DIM)
        .await
        .expect("buffer flush");
    assert!(report.clusters >= 1, "the high event touched a cluster");
    let cluster = load_cluster(exec.as_ref(), &high.cluster_id, DIM)
        .await
        .expect("load cluster")
        .expect("cluster row");
    assert!(cluster.member_count >= 1, "the cluster state persisted");

    enqueue_reflection(&tasks, &project, &high, "tester", 5).await;
    let active = tasks.active().await.expect("active tasks");
    let reflections: Vec<_> = active
        .iter()
        .filter(|row| row.kind == "memory_reflect")
        .collect();
    assert_eq!(reflections.len(), 1, "exactly one reflection task");
    let task = reflections[0];
    assert_eq!(task.project.as_deref(), Some(project.as_str()));
    let task_params = task.params.as_ref().expect("task params");
    assert_eq!(
        task_params.cluster_id.as_deref(),
        Some(high.cluster_id.as_str())
    );
    assert_eq!(
        task_params.invariant_id.as_deref(),
        Some(invariant_plain.as_str())
    );

    // 5. A second high-surprise event inside the cooldown is gated: the gate
    //    fires, the claim does not.
    let (_, cooldown) = add(&service, &project, "another topic", embedding(2), true).await;
    let cooldown = cooldown.expect("dynamics event");
    assert!(cooldown.reflection, "the gate still fires");
    assert!(
        !cooldown.reflection_queued,
        "the cooldown must suppress a second task"
    );
    enqueue_reflection(&tasks, &project, &cooldown, "tester", 5).await;
    let active = tasks.active().await.expect("active tasks");
    assert_eq!(
        active
            .iter()
            .filter(|row| row.kind == "memory_reflect")
            .count(),
        1,
        "the cooldown keeps exactly one task"
    );

    // 6. Shadow: same sequence, no cluster write, no task.
    let shadow_project = format!("repo:⟨wq9t24_{}_shadow⟩", uuid::Uuid::new_v4().simple());
    let mut shadow = SearchService::new(Some(exec.clone()), None);
    shadow.dynamics = settings("shadow");
    let (_, shadow_seed) = add(&shadow, &shadow_project, "seed", embedding(0), true).await;
    assert!(shadow_seed
        .expect("shadow seed")
        .combined_surprise
        .is_none());
    let (_, shadow_high) = add(&shadow, &shadow_project, "orthogonal", embedding(1), true).await;
    let shadow_high = shadow_high.expect("shadow event");
    assert!(
        shadow_high.reflection,
        "shadow must compute the gate it would apply"
    );
    assert!(!shadow_high.reflection_queued, "shadow never queues a task");
    assert!(
        load_cluster(exec.as_ref(), &shadow_high.cluster_id, DIM)
            .await
            .expect("shadow load")
            .is_none(),
        "shadow never writes the cluster"
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}

/// WQ-9 T2.5: the reflection pass claims the queued task, writes one
/// `reasoning` memory with the cluster provenance, and a second run inside the
/// cooldown is idempotent (no double supersession, no second AI call).
#[tokio::test]
async fn reflection_writes_one_reasoning_memory_and_skips_the_cooldown_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ibis_ai::{AIProvider, AiError, Candidate, Content, Part};
    use ibis_db::value::Value;
    use ibis_optimization::Optimizer;
    use ibis_search::memory::dynamics::repo::{
        upsert_cluster, ClusterExpect, ClusterKey, ClusterState,
    };
    use ibis_server::tasks::NewTask;

    struct ReflectionAi {
        generate_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl AIProvider for ReflectionAi {
        fn name(&self) -> &str {
            "reflection-fake"
        }
        async fn is_functional(&self) -> bool {
            true
        }
        async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
            Ok(vec![0.1; DIM])
        }
        async fn generate_content(
            &self,
            _contents: &[Content],
            _config: ibis_ai::types::GenerationConfig,
        ) -> Result<Candidate, AiError> {
            self.generate_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Candidate {
                content: Content {
                    role: "model".into(),
                    parts: vec![Part {
                        text: r#"{"action":"create","kind":"reasoning","title":"Reflection: crates","content":"The crates cluster contradicts the slow invariant; future fixes must preserve the boundary.","confidence":0.82,"merge_with":"","invariant_status":"violated","details":{}}"#.into(),
                    }],
                },
                finish_reason: "STOP".into(),
                usage_metadata: None,
            })
        }
    }

    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let project = "repo:⟨proj⟩";
    let ai = Arc::new(ReflectionAi {
        generate_calls: AtomicUsize::new(0),
    });
    let service = Arc::new(SearchService::new(
        Some(exec.clone()),
        Some(ai.clone() as Arc<dyn AIProvider>),
    ));

    // Two decisions in the `crates` directory and one slow invariant.
    let mut first = AddMemoryParams {
        project_name: project.into(),
        kind: "decision".into(),
        title: "Use a single writer".into(),
        content: "The crate boundary is enforced by one writer.".into(),
        visibility: "team".into(),
        confidence: Some(0.8),
        embedding: vec![0.1; DIM],
        provenance_source_path: "crates/a.rs".into(),
        ..Default::default()
    };
    let _first_id = service
        .add_memory(&ActorContext::LOCAL, &mut first)
        .await
        .expect("first decision");
    let mut second = first.clone();
    second.title = "Use a lease".into();
    second.content = "The boundary uses a lease.".into();
    second.provenance_source_path = "crates/b.rs".into();
    service
        .add_memory(&ActorContext::LOCAL, &mut second)
        .await
        .expect("second decision");

    let mut invariant = AddMemoryParams {
        project_name: project.into(),
        kind: "rule".into(),
        title: "The boundary is read-only".into(),
        content: "Only the writer mutates the boundary.".into(),
        visibility: "team".into(),
        confidence: Some(0.9),
        embedding: vec![0.1; DIM],
        ..Default::default()
    };
    let invariant_id = service
        .add_memory(&ActorContext::LOCAL, &mut invariant)
        .await
        .expect("invariant");
    exec.smart_query(
        &format!("UPDATE {invariant_id} SET memory_tier = 'slow', status = 'current';"),
        ibis_db::executor::Vars::new(),
    )
    .await
    .expect("slow invariant");

    // The cluster the ingest hook would have persisted.
    let key = ClusterKey::new(
        project,
        "team",
        "memory",
        "memory:proj:team:crates:decision",
    )
    .with_repo_id(project);
    let mut cluster = ClusterState::new(&key.record_id(), &key);
    cluster.slots = vec![vec![0.1; DIM]];
    cluster.slot_weights = vec![1.0];
    cluster.momentum_vec = vec![0.01; DIM];
    cluster.momentum_acc = 0.9;
    cluster.member_count = 2;
    cluster.surprise_mean = 0.4;
    upsert_cluster(
        exec.as_ref(),
        DIM,
        &cluster.to_upsert().expect("cluster payload"),
        ClusterExpect::Any,
    )
    .await
    .expect("cluster")
    .expect("applied");
    let cluster_id = key.record_id();

    let store = Arc::new(DbTaskStore::new(exec.clone()));
    let tasks = TaskRunner::new(store, TaskPolicy::default(), CancellationToken::new());
    tasks
        .enqueue(
            NewTask::memory_reflect(project, &cluster_id, Some(&invariant_id), Some(0.9), "test")
                .expect("envelope"),
        )
        .await
        .expect("enqueue");

    let mut optimizer = Optimizer::new(
        Some(exec.clone()),
        Some(ai.clone() as Arc<dyn AIProvider>),
        Some(service.clone()),
    );
    optimizer.embedding_dimensions = DIM;
    let outcome = tasks
        .run_reflection(
            &optimizer,
            project,
            &cluster_id,
            Some(&invariant_id),
            Some(0.9),
        )
        .await
        .expect("run reflection");
    assert!(
        matches!(
            outcome,
            ibis_server::tasks::TaskRunOutcome::Completed { .. }
        ),
        "{outcome:?}"
    );
    assert_eq!(ai.generate_calls.load(Ordering::SeqCst), 1);

    let outcome = exec
        .smart_query(
            "SELECT count() AS n FROM memory WHERE kind = 'reasoning' AND details.cluster_id = $cluster GROUP ALL;",
            ibis_db::executor::Vars::from([(
                "cluster".to_string(),
                Value::from_t(cluster_id.as_str()),
            )]),
        )
        .await
        .expect("reasoning count");
    let values = ibis_search::rows::normalize_rows(&outcome).unwrap_or_default();
    let reasoning = ibis_search::rows::object_rows(&values)
        .first()
        .map(|row| ibis_search::rows::numeric_float(ibis_search::rows::field(row, "n")) as i64)
        .unwrap_or(0);
    assert_eq!(reasoning, 1, "one reflection memory");

    // A second run inside the cooldown skips the write and the AI call.
    let second_outcome = tasks
        .run_reflection(
            &optimizer,
            project,
            &cluster_id,
            Some(&invariant_id),
            Some(0.9),
        )
        .await
        .expect("second reflection");
    assert!(matches!(
        second_outcome,
        ibis_server::tasks::TaskRunOutcome::Completed { .. }
    ));
    assert_eq!(
        ai.generate_calls.load(Ordering::SeqCst),
        1,
        "the cooldown skip happens before the AI call"
    );
    let outcome = exec
        .smart_query(
            "SELECT count() AS n FROM memory WHERE kind = 'reasoning' AND details.cluster_id = $cluster GROUP ALL;",
            ibis_db::executor::Vars::from([(
                "cluster".to_string(),
                Value::from_t(cluster_id.as_str()),
            )]),
        )
        .await
        .expect("reasoning count after retry");
    let values = ibis_search::rows::normalize_rows(&outcome).unwrap_or_default();
    let reasoning_after = ibis_search::rows::object_rows(&values)
        .first()
        .map(|row| ibis_search::rows::numeric_float(ibis_search::rows::field(row, "n")) as i64)
        .unwrap_or(0);
    assert_eq!(reasoning_after, 1, "no double supersession");

    // The reflection carries the invariant verdict in details.
    let outcome = exec
        .smart_query(
            "SELECT details.invariant_status AS status FROM memory WHERE kind = 'reasoning' \
             AND details.cluster_id = $cluster LIMIT 1;",
            ibis_db::executor::Vars::from([(
                "cluster".to_string(),
                Value::from_t(cluster_id.as_str()),
            )]),
        )
        .await
        .expect("status query");
    let values = ibis_search::rows::normalize_rows(&outcome).unwrap_or_default();
    let status = ibis_search::rows::object_rows(&values)
        .first()
        .map(|row| ibis_search::rows::scalar_string(ibis_search::rows::field(row, "status")))
        .unwrap_or_default();
    assert_eq!(status, "violated");

    drop_scratch(exec.as_ref(), &db_name).await;
}
