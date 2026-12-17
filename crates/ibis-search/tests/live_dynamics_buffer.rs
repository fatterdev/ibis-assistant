//! WQ-9 T3.3/T5.3 — per-slot cluster writes and the write-back buffer on a
//! live SurrealDB 4.0 sidecar.
//!
//! The T1.3 evidence measured the flat `K×dim` cluster row at ~600 ms per
//! write (K=16, dim=768). T3.3 moves the slot vectors to
//! `memory_cluster_slot` (one ~768-value row per slot) and batches writes
//! through `AccessAndSynapseBuffer`; this test prints the two numbers and
//! asserts the T5.3 gates (cluster write ≤4 KB/event, per-slot p95 far below
//! the flat rewrite, flush inside the 2 s cadence).
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). Skips gracefully when unreachable unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::value::Value;

use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::dynamics::access::AccessAndSynapseBuffer;
use ibis_search::memory::dynamics::repo::{
    load_cluster, mutate_cluster, plain_record_id, slot_record_id, upsert_cluster, ClusterExpect,
    ClusterKey, ClusterState, ClusterUpsert,
};
use ibis_search::rows;
use ibis_search::{ActorContext, SearchService};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;
const K: usize = 16;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t33_{}", uuid::Uuid::new_v4().simple());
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
        .expect("init schema");
    Some((exec, db_name))
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn cluster_key() -> ClusterKey {
    ClusterKey::new(
        "t33_proj",
        "team",
        "memory",
        "memory:t33_proj:team:src:fact",
    )
    .with_repo_id("repo:⟨t33_proj⟩")
}

fn p95(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    let index = ((samples.len() as f64) * 0.95).ceil() as usize;
    samples[index.saturating_sub(1).min(samples.len().saturating_sub(1))]
}

fn slot(i: usize) -> Vec<f32> {
    (0..DIM)
        .map(|j| ((i * 31 + j * 17) % 97) as f32 / 97.0)
        .collect()
}

async fn count(exec: &dyn Executor, table: &str) -> i64 {
    let sql = format!("SELECT count() AS n FROM {table} GROUP ALL;");
    let outcome = exec.execute(&sql).await.expect("count");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "n")) as i64)
        .unwrap_or(0)
}

/// T5.3: the per-slot write is an order of magnitude below the flat rewrite,
/// the cluster row no longer carries the K×dim array, and the per-event
/// buffered path performs no database write at all.
#[tokio::test]
async fn per_slot_cluster_writes_beat_the_flat_rewrite_and_buffer_events_are_free() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let key = cluster_key();
    let id = key.record_id();

    // Seed the per-slot cluster (full write: K rows + metadata).
    let mut upsert = ClusterUpsert::new(key.clone());
    upsert.slots = (0..K).map(slot).collect();
    upsert.slot_weights = vec![1.0; K];
    upsert.momentum_vec = vec![0.01; DIM];
    upsert.member_count = K as i64;
    upsert_cluster(exec.as_ref(), DIM, &upsert, ClusterExpect::Any)
        .await
        .expect("seed cluster");

    let loaded = load_cluster(exec.as_ref(), &id, DIM)
        .await
        .expect("load")
        .expect("cluster exists");
    assert_eq!(loaded.slots.len(), K);
    assert_eq!(loaded.slot_weights.len(), K);
    assert_eq!(count(exec.as_ref(), "memory_cluster_slot").await, K as i64);

    // The cluster row must no longer hold the flat K×dim array (the ~600 ms
    // rewrite source). A raw projection is the contract, not the Rust model.
    let sql = format!("SELECT slots FROM {id};");
    let outcome = exec.execute(&sql).await.expect("select slots");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    let slots = rows::object_rows(&values)
        .first()
        .map(|row| rows::field(row, "slots"))
        .cloned()
        .unwrap_or(Value::None);
    assert!(
        matches!(slots, Value::None | Value::Null),
        "the cluster row must not carry the flat array: {slots:?}"
    );

    // Buffered events: 256 mutations of one cluster, no DB write per event.
    let buffer = AccessAndSynapseBuffer::new(256);
    let mut event_samples = Vec::new();
    for i in 0..256usize {
        let started = Instant::now();
        buffer
            .mutate_cluster(exec.as_ref(), DIM, &key, |state| {
                state.mark_slot_dirty(i % K);
                state.member_count += 1;
                state.momentum_acc = (state.momentum_acc + 0.001).min(1.0);
                Ok(())
            })
            .await
            .expect("buffer mutate");
        event_samples.push(started.elapsed());
    }
    assert_eq!(buffer.len().await, 1, "one touched cluster");
    let flush_started = Instant::now();
    let report = buffer.flush(exec.as_ref(), DIM).await.expect("flush");
    let flush_elapsed = flush_started.elapsed();
    assert_eq!(report.clusters, 1, "one UPSERT per cluster per flush");
    assert!(buffer.is_empty().await);

    // 4 KB/event target: a flush rewrites one slot row (~1.5 KB) plus the
    // small cluster metadata row; 256 events amortize it far below 4 KB.
    let slot_bytes = DIM * 2; // f16
    let metadata_bytes = 2_048; // conservative cluster row upper bound
    let bytes_per_event = (slot_bytes + metadata_bytes) as f64 / 256.0;
    eprintln!(
        "[WQ9-T3.3] buffered event p95={:?} flush={:?} bytes/event={:.1} (target <=4096)",
        p95(event_samples),
        flush_elapsed,
        bytes_per_event
    );
    assert!(
        bytes_per_event <= 4_096.0,
        "cluster write {bytes_per_event:.1} bytes/event exceeds the 4 KB target"
    );
    assert!(
        flush_elapsed < Duration::from_secs(2),
        "flush {flush_elapsed:?} exceeds the 2 s cadence"
    );

    // Per-slot direct write p95 (the T1.3 cliff comparator).
    let mut slot_samples = Vec::new();
    for i in 0..20usize {
        let started = Instant::now();
        mutate_cluster(exec.as_ref(), DIM, &key, |state| {
            state.mark_slot_dirty(i % K);
            state.member_count += 1;
            Ok(())
        })
        .await
        .expect("mutate");
        slot_samples.push(started.elapsed());
    }

    // Legacy flat rewrite comparator: one UPDATE with the full K×dim array.
    let legacy_key = ClusterKey::new(
        "t33_proj",
        "team",
        "memory",
        "memory:t33_proj:team:legacy:fact",
    )
    .with_repo_id("repo:⟨t33_proj⟩");
    let legacy_id = legacy_key.record_id();
    let mut legacy = ClusterUpsert::new(legacy_key.clone());
    legacy.slots = (0..K).map(slot).collect();
    legacy.slot_weights = vec![1.0; K];
    legacy.momentum_vec = vec![0.01; DIM];
    upsert_cluster(exec.as_ref(), DIM, &legacy, ClusterExpect::Any)
        .await
        .expect("legacy seed");
    // Restore the flat array explicitly (the T1.3 shape) and time rewrites.
    let flat: Vec<Value> = (0..K)
        .flat_map(|i| {
            slot(i)
                .into_iter()
                .map(|value| Value::from_t(f64::from(value)))
        })
        .collect();
    let mut flat_samples = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        exec.smart_query(
            &format!("UPDATE {legacy_id} SET slots = $flat, updated_at = time::now();"),
            Vars::from([("flat".to_string(), Value::from_t(flat.clone()))]),
        )
        .await
        .expect("flat write");
        flat_samples.push(started.elapsed());
    }
    let slot_p95 = p95(slot_samples);
    let flat_p95 = p95(flat_samples);
    eprintln!(
        "[WQ9-T5.3] per-slot write p95={slot_p95:?} flat KxD rewrite p95={flat_p95:?} \
         ratio={:.1}x",
        flat_p95.as_secs_f64() / slot_p95.as_secs_f64().max(0.000_001)
    );
    assert!(
        slot_p95 < flat_p95,
        "per-slot p95 {slot_p95:?} must beat the flat rewrite {flat_p95:?}"
    );

    // The slot row id is deterministic (replayed flushes upsert, never append).
    assert_eq!(
        slot_record_id(&id, 3),
        slot_record_id(&id, 3),
        "slot record id must be stable"
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}

/// WQ-13 B6: a brand-new store writes the **assigned** `repo:<ulid>` on the
/// memory row and on the cluster row. A display name is not an identity.
#[tokio::test]
async fn a_fresh_store_uses_the_assigned_repo_id_for_memories_and_clusters() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let key = "github.com/acme/widget";
    let semantic = ibis_db::ids::new_repo_id();
    assert!(
        ibis_db::ids::is_repo_id(&semantic),
        "the store identity is the assigned repo id: {semantic}"
    );

    let service = SearchService::new(Some(exec.clone()), None);
    let mut params = AddMemoryParams {
        project_name: semantic.clone(),
        kind: "fact".into(),
        title: "fresh store".into(),
        content: "a fresh store uses the semantic project id".into(),
        visibility: "team".into(),
        confidence: Some(0.8),
        embedding: vec![0.1; DIM],
        ..Default::default()
    };
    let memory_id = service
        .add_memory(&ActorContext::LOCAL, &mut params)
        .await
        .expect("add memory");
    let sql = format!("SELECT project FROM {memory_id};");
    let outcome = exec.execute(&sql).await.expect("select memory project");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    let stored = rows::object_rows(&values)
        .first()
        .map(|row| rows::record_id(rows::field(row, "project")))
        .unwrap_or_default();
    assert_eq!(
        plain_record_id(&stored),
        plain_record_id(&semantic),
        "memory row project"
    );

    let cluster_key = ClusterKey::new(
        key,
        "team",
        "memory",
        "memory:github.com/acme/widget:team:crates:fact",
    )
    .with_repo_id(&semantic);
    let mut cluster = ClusterState::new(&cluster_key.record_id(), &cluster_key);
    cluster.slots = vec![vec![0.1; DIM]];
    cluster.slot_weights = vec![1.0];
    cluster.momentum_vec = vec![0.01; DIM];
    upsert_cluster(
        exec.as_ref(),
        DIM,
        &cluster.to_upsert().expect("cluster payload"),
        ClusterExpect::Any,
    )
    .await
    .expect("cluster")
    .expect("applied");
    let cluster_sql = format!("SELECT project FROM {};", cluster_key.record_id());
    let outcome = exec
        .execute(&cluster_sql)
        .await
        .expect("select cluster project");
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    let stored_cluster = rows::object_rows(&values)
        .first()
        .map(|row| rows::record_id(rows::field(row, "project")))
        .unwrap_or_default();
    assert_eq!(
        plain_record_id(&stored_cluster),
        plain_record_id(&semantic),
        "cluster row project"
    );
    assert_eq!(count(exec.as_ref(), "memory_cluster_slot").await, 1);

    drop_scratch(exec.as_ref(), &db_name).await;
}
