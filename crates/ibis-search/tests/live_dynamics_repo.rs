//! Live dynamics repository (WQ-9 `T1.3`): the T1.3 SQL surface against the
//! live SurrealDB 4.0 sidecar — slot-state roundtrip at the configured
//! dimension, atomic cluster CAS under concurrent writers, idempotent
//! `co_activated` edges, all-or-nothing buffer flushes, synapse state and the
//! bounded spreading prefetch (with its p95).
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). Every test creates its own `t13_*` scratch database, runs the
//! SCHEMAFULL DDL at the dimension the test configures, and drops it at the
//! end; when the server is unreachable the test skips gracefully unless
//! `IBIS_LIVE_REQUIRED=1`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::tables::MemoryClusterRow;
use ibis_db::value::{Value, F64, I64};

use ibis_search::memory::dynamics::repo::{
    cluster_record_id, co_activated_edge_id, flush_buffer_batch, load_cluster, load_cluster_by_key,
    load_edges_for_spreading, load_synapse, mutate_cluster, plain_record_id, relate_co_activated,
    update_synapse, upsert_cluster, AccessEvent, BufferBatch, ClusterExpect, ClusterKey,
    ClusterState, ClusterUpsert, FlushReport, SynapseEvent, SynapseState,
};
use ibis_search::memory::dynamics::synapse;
use ibis_search::rows;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";

// ---------------------------------------------------------------------------
// scratch-DB lifecycle
// ---------------------------------------------------------------------------

/// Connects to the sidecar on a fresh `t13_*` scratch database initialized at
/// `dim` (the effective embedding dimension of this store). Returns `None`
/// when unreachable (test skips).
async fn connect_scratch(dim: usize) -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t13_{}", uuid::Uuid::new_v4().simple());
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
    schema::init_schema_with_dimension(exec.as_ref(), dim)
        .await
        .expect("init schema at the configured dimension");
    Some((exec, db_name))
}

async fn drop_scratch(exec: &dyn Executor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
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

/// Seeds one memory row at an explicit record id (no embedding: the dynamics
/// tables never read it).
async fn seed_memory(exec: &dyn Executor, id: &str, content: &str) {
    assert!(
        ibis_db::ids::is_safe_record_id(id),
        "test fixture id must be safe: {id}"
    );
    exec.smart_query(
        &format!("CREATE {id} SET content = $content, kind = 'fact';"),
        Vars::from([("content".to_string(), Value::from_t(content))]),
    )
    .await
    .expect("seed memory");
}

fn cluster_key() -> ClusterKey {
    ClusterKey::new(
        "t13_proj",
        "team",
        "memory",
        "memory:t13_proj:team:src:fact",
    )
    .with_repo_id("repo:⟨t13_proj⟩")
}

// ---------------------------------------------------------------------------
// 1. cluster roundtrip at the configured dimension
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cluster_roundtrip_respects_the_configured_dimension() {
    const DIM: usize = 8;
    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };

    let key = cluster_key();
    let id = key.record_id();
    assert_eq!(id, cluster_record_id(&key.anchor_key));

    // New cluster: no row yet.
    assert!(load_cluster(exec.as_ref(), &id, DIM)
        .await
        .expect("load absent")
        .is_none());

    // First write: two slots at the configured dimension + momentum.
    let mut state = ClusterState::new(&id, &key);
    state.slots = vec![vec![0.5; DIM], vec![-0.25; DIM]];
    state.slot_weights = vec![1.0, 0.5];
    state.momentum_vec = vec![0.125; DIM];
    state.member_count = 2;
    state.surprise_mean = 0.4;
    state.surprise_m2 = 0.08;
    let written = upsert_cluster(
        exec.as_ref(),
        DIM,
        &state.to_upsert().expect("payload"),
        ClusterExpect::Any,
    )
    .await
    .expect("upsert cluster")
    .expect("blind upsert always applies");
    assert_eq!(written.slot_count(), 2);
    assert!(written.version().is_some(), "the server stamps updated_at");
    assert_eq!(written.member_count, 2);
    assert_eq!(written.scope.as_deref(), Some("team"));
    assert_eq!(
        written.project.as_deref(),
        Some(ibis_db::ids::format_record_id("repo", "t13_proj").as_str())
    );

    // Roundtrip through the typed row decoder (f16 coercion: tolerance).
    let loaded = load_cluster(exec.as_ref(), &id, DIM)
        .await
        .expect("load cluster")
        .expect("row exists");
    assert_eq!(loaded.slot_count(), 2);
    for (got, want) in loaded.slots[0].iter().zip(state.slots[0].iter()) {
        assert!((got - want).abs() < 1e-3, "slot roundtrip {got} vs {want}");
    }
    assert!((loaded.momentum_vec[0] - 0.125).abs() < 1e-3);
    assert_eq!(loaded.member_count, 2);
    assert!((loaded.surprise_m2 - 0.08).abs() < 1e-6);

    // By key: same row.
    let by_key = load_cluster_by_key(exec.as_ref(), &key, DIM)
        .await
        .expect("load by key")
        .expect("row exists");
    assert_eq!(by_key.id, id);

    // Wrong dimension is a decode error, never a guess.
    let err = load_cluster(exec.as_ref(), &id, 3)
        .await
        .expect_err("dim 3");
    assert!(err.to_string().contains("multiple of dimension 3"), "{err}");

    // Dimension violations are refused before any SQL.
    let mut bad = ClusterState::new(&id, &key);
    bad.slots = vec![vec![0.1; DIM - 1]];
    assert!(upsert_cluster(
        exec.as_ref(),
        DIM,
        &bad.to_upsert().expect("payload"),
        ClusterExpect::Any,
    )
    .await
    .is_err());
    assert!(
        load_cluster(exec.as_ref(), &id, 0).await.is_err(),
        "dim 0 is unusable"
    );

    // The typed row is also readable through the T1.2 decoder; T3.3 moved the
    // slot vectors to `memory_cluster_slot`, so the cluster row carries none.
    let sql = format!("SELECT * FROM {id};");
    let raw = exec.execute(&sql).await.expect("raw select");
    let typed: Vec<MemoryClusterRow> = raw.rows(&sql).expect("decode");
    assert_eq!(typed.len(), 1);
    assert!(
        typed[0].slots.is_none(),
        "slots live in memory_cluster_slot"
    );
    assert_eq!(count(exec.as_ref(), "memory_cluster_slot").await, 2);

    drop_scratch(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 2. concurrency: no lost slot state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_cluster_writers_never_lose_slot_state() {
    const DIM: usize = 16;
    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };
    let key = cluster_key();
    let id = key.record_id();

    // Seed one slot so every writer mutates real state.
    let mut seed = ClusterState::new(&id, &key);
    seed.slots = vec![vec![0.25; DIM]];
    seed.slot_weights = vec![1.0];
    upsert_cluster(
        exec.as_ref(),
        DIM,
        &seed.to_upsert().expect("payload"),
        ClusterExpect::Any,
    )
    .await
    .expect("seed")
    .expect("applied");

    // Eight writers, one increment each, all through the CAS cycle.
    let writers = 8;
    let mut tasks = Vec::new();
    for writer in 0..writers {
        let exec = exec.clone();
        let key = key.clone();
        tasks.push(tokio::spawn(async move {
            mutate_cluster(exec.as_ref(), DIM, &key, |state| {
                state.member_count += 1;
                state.momentum_acc = (state.momentum_acc + 0.01).min(1.0);
                state.slot_weights[0] =
                    (state.slot_weights[0] + 0.001 * (writer + 1) as f32).min(2.0);
                Ok(())
            })
            .await
        }));
    }
    let mut failures = 0;
    for task in tasks {
        if task.await.expect("join").is_err() {
            failures += 1;
        }
    }
    assert_eq!(
        failures, 0,
        "every CAS cycle converges within the retry budget"
    );

    let loaded = load_cluster(exec.as_ref(), &id, DIM)
        .await
        .expect("load")
        .expect("row");
    assert_eq!(loaded.member_count, writers as i64, "no lost increment");
    assert_eq!(
        count(exec.as_ref(), "memory_cluster").await,
        1,
        "exactly one row"
    );
    assert!(loaded.slot_weights[0] > 1.0, "weights compose");
    assert!(loaded.momentum_acc > 0.0);

    // A stale CAS version is detected, not applied.
    let stale = loaded.version().expect("version");
    let mut next = loaded.to_upsert().expect("payload");
    next.member_count = 999;
    let first = upsert_cluster(exec.as_ref(), DIM, &next, ClusterExpect::Version(stale))
        .await
        .expect("cas")
        .expect("first cas applies");
    assert_eq!(first.member_count, 999);
    let second = upsert_cluster(exec.as_ref(), DIM, &next, ClusterExpect::Version(stale))
        .await
        .expect("stale cas");
    assert!(second.is_none(), "the stale version must not overwrite");
    let loaded = load_cluster(exec.as_ref(), &id, DIM)
        .await
        .expect("reload")
        .expect("row");
    assert_eq!(loaded.member_count, 999);

    // `mutate_cluster` also creates a missing cluster (blind UPSERT on the
    // deterministic id) with the key metadata in place.
    let fresh_key = ClusterKey::new(
        "t13_proj",
        "personal:alice",
        "file",
        "file:t13_proj:personal:alice:src:foo",
    )
    .with_repo_id("repo:⟨t13_proj⟩");
    let created = mutate_cluster(exec.as_ref(), DIM, &fresh_key, |state| {
        state.slots.push(vec![0.5; DIM]);
        state.slot_weights.push(1.0);
        state.member_count = 1;
        Ok(())
    })
    .await
    .expect("create via mutate");
    assert_eq!(created.id, fresh_key.record_id());
    assert_eq!(created.member_count, 1);
    assert_eq!(created.scope.as_deref(), Some("personal:alice"));
    assert_eq!(
        created.anchor_key.as_deref(),
        Some("file:t13_proj:personal:alice:src:foo")
    );
    assert!(created.version().is_some());
    assert_eq!(count(exec.as_ref(), "memory_cluster").await, 2);

    drop_scratch(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 3. idempotent co_activated edges
// ---------------------------------------------------------------------------

#[tokio::test]
async fn co_activated_edges_are_idempotent() {
    const DIM: usize = 8;
    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };
    for key in ["t13_a", "t13_b", "t13_c"] {
        let id = format!("memory:⟨{key}⟩");
        seed_memory(exec.as_ref(), &id, key).await;
    }
    let a = "memory:⟨t13_a⟩";
    let b = "memory:⟨t13_b⟩";
    let c = "memory:⟨t13_c⟩";

    let state = SynapseState {
        synaptic_weight: Some(F64(1.2)),
        glial_trace: Some(F64(0.25)),
        coactivation_count: Some(I64(2)),
        last_coactivated_at: None,
        last_session_key: Some("session-1".to_string()),
    };
    let id = relate_co_activated(exec.as_ref(), a, b, &state)
        .await
        .expect("relate");
    assert_eq!(id, co_activated_edge_id(a, b));
    assert_eq!(count(exec.as_ref(), "co_activated").await, 1);

    // Replay: same pair → same edge, updated state, never a duplicate.
    let replay = SynapseState {
        synaptic_weight: Some(F64(1.4)),
        glial_trace: Some(F64(0.5)),
        coactivation_count: Some(I64(3)),
        last_coactivated_at: None,
        last_session_key: Some("session-2".to_string()),
    };
    let id2 = relate_co_activated(exec.as_ref(), a, b, &replay)
        .await
        .expect("replay");
    assert_eq!(id2, id);
    assert_eq!(
        count(exec.as_ref(), "co_activated").await,
        1,
        "no duplicate edge"
    );

    let loaded = load_synapse(exec.as_ref(), &id)
        .await
        .expect("load synapse")
        .expect("edge");
    assert!((loaded.synaptic_weight.expect("w").0 - 1.4).abs() < 1e-6);
    assert!((loaded.glial_trace.expect("g").0 - 0.5).abs() < 1e-6);
    assert_eq!(loaded.coactivation_count.expect("c").0, 3);
    assert_eq!(loaded.last_session_key.as_deref(), Some("session-2"));
    assert!(loaded.last_coactivated_at.is_some());

    // Concurrent replays of the same pair: still exactly one edge.
    let mut tasks = Vec::new();
    for index in 0..4 {
        let exec = exec.clone();
        let state = SynapseState {
            synaptic_weight: Some(F64(1.0 + index as f64 * 0.1)),
            glial_trace: Some(F64(0.1)),
            coactivation_count: Some(I64(index)),
            last_coactivated_at: None,
            last_session_key: Some(format!("s-{index}")),
        };
        tasks.push(tokio::spawn(async move {
            relate_co_activated(exec.as_ref(), "memory:⟨t13_a⟩", "memory:⟨t13_b⟩", &state).await
        }));
    }
    for task in tasks {
        task.await.expect("join").expect("concurrent relate");
    }
    assert_eq!(
        count(exec.as_ref(), "co_activated").await,
        1,
        "one edge after concurrency"
    );

    // A second, different pair is a different edge (order-sensitive id).
    let other = relate_co_activated(exec.as_ref(), a, c, &state)
        .await
        .expect("other edge");
    assert_ne!(other, id);
    assert_eq!(count(exec.as_ref(), "co_activated").await, 2);

    // Invalid endpoints are refused before any SQL.
    assert!(
        relate_co_activated(exec.as_ref(), "symbol:⟨x⟩", b, &state)
            .await
            .is_err(),
        "in must be a memory"
    );
    assert!(
        relate_co_activated(exec.as_ref(), a, "repo:⟨r⟩", &state)
            .await
            .is_err(),
        "out table is constrained"
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 4. atomic buffer flush (all-or-nothing) + batching
// ---------------------------------------------------------------------------

#[tokio::test]
async fn flush_buffer_batch_is_atomic_and_batched() {
    const DIM: usize = 8;
    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };
    for key in ["t13_a", "t13_b", "t13_c"] {
        let id = format!("memory:⟨{key}⟩");
        seed_memory(exec.as_ref(), &id, key).await;
    }
    let mut cluster = ClusterUpsert::new(cluster_key());
    cluster.slots = vec![vec![0.5; DIM]];
    cluster.slot_weights = vec![1.0];
    cluster.member_count = 1;

    let batch = BufferBatch {
        accesses: vec![
            AccessEvent {
                memory: "memory:⟨t13_a⟩".to_string(),
                session_key: Some("s1".to_string()),
                actor: Some("alice".to_string()),
                channel: "vector".to_string(),
                query_hash: Some("sha256:aaa".to_string()),
                score: Some(0.9),
            },
            AccessEvent {
                memory: "memory:⟨t13_b⟩".to_string(),
                session_key: Some("s1".to_string()),
                actor: None,
                channel: "lexical".to_string(),
                query_hash: None,
                score: None,
            },
        ],
        synapses: vec![SynapseEvent {
            from: "memory:⟨t13_a⟩".to_string(),
            to: "memory:⟨t13_b⟩".to_string(),
            state: SynapseState {
                synaptic_weight: Some(F64(1.1)),
                glial_trace: Some(F64(0.2)),
                coactivation_count: Some(I64(1)),
                last_coactivated_at: None,
                last_session_key: Some("s1".to_string()),
            },
            last_decay_at: None,
        }],
        clusters: vec![cluster],
    };
    let report = flush_buffer_batch(exec.as_ref(), DIM, &batch)
        .await
        .expect("flush");
    assert_eq!(
        report,
        FlushReport {
            accesses: 2,
            synapses: 1,
            clusters: 1
        }
    );
    assert_eq!(count(exec.as_ref(), "memory_access").await, 2);
    assert_eq!(count(exec.as_ref(), "co_activated").await, 1);
    assert_eq!(count(exec.as_ref(), "memory_cluster").await, 1);

    // A replay of the same batch adds accesses (they are events) but never a
    // second edge and never a second cluster row.
    flush_buffer_batch(exec.as_ref(), DIM, &batch)
        .await
        .expect("replay");
    assert_eq!(count(exec.as_ref(), "memory_access").await, 4);
    assert_eq!(count(exec.as_ref(), "co_activated").await, 1);
    assert_eq!(count(exec.as_ref(), "memory_cluster").await, 1);

    // An empty batch is a no-op report (no SQL, no rows).
    let empty = flush_buffer_batch(exec.as_ref(), DIM, &BufferBatch::default())
        .await
        .expect("empty");
    assert_eq!(empty, FlushReport::default());

    // Bad input fails closed before any SQL.
    let before_access = count(exec.as_ref(), "memory_access").await;
    let mut bad = BufferBatch::default();
    bad.accesses.push(AccessEvent {
        memory: "memory:⟨t13_a⟩; DELETE memory;".to_string(),
        session_key: None,
        actor: None,
        channel: "vector".to_string(),
        query_hash: None,
        score: None,
    });
    assert!(flush_buffer_batch(exec.as_ref(), DIM, &bad).await.is_err());
    assert_eq!(count(exec.as_ref(), "memory_access").await, before_access);

    drop_scratch(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 4b. the flush transaction is all-or-nothing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn flush_buffer_batch_rolls_back_the_whole_batch() {
    const DIM: usize = 8;
    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };
    for key in ["t13_a", "t13_b", "t13_c"] {
        let id = format!("memory:⟨{key}⟩");
        seed_memory(exec.as_ref(), &id, key).await;
    }
    // A UNIQUE index on the session key makes the second access of one flush
    // fail; the whole transaction must roll back (accesses + edges).
    exec.execute(
        "DEFINE INDEX IF NOT EXISTS t13_access_uniq ON TABLE memory_access COLUMNS session_key UNIQUE;",
    )
    .await
    .expect("uniq index");

    let broken = BufferBatch {
        accesses: vec![
            AccessEvent {
                memory: "memory:⟨t13_a⟩".to_string(),
                session_key: Some("dup".to_string()),
                actor: None,
                channel: "manual".to_string(),
                query_hash: None,
                score: None,
            },
            AccessEvent {
                memory: "memory:⟨t13_c⟩".to_string(),
                session_key: Some("dup".to_string()),
                actor: None,
                channel: "manual".to_string(),
                query_hash: None,
                score: None,
            },
        ],
        synapses: vec![SynapseEvent {
            from: "memory:⟨t13_b⟩".to_string(),
            to: "memory:⟨t13_c⟩".to_string(),
            state: SynapseState::default(),
            last_decay_at: None,
        }],
        clusters: vec![ClusterUpsert::new(cluster_key())],
    };
    let err = flush_buffer_batch(exec.as_ref(), DIM, &broken)
        .await
        .expect_err("the unique index must abort the batch");
    assert!(
        err.to_string().to_lowercase().contains("transaction")
            || err.to_string().to_lowercase().contains("index"),
        "{err}"
    );
    assert_eq!(
        count(exec.as_ref(), "memory_access").await,
        0,
        "no partial access row"
    );
    assert_eq!(
        count(exec.as_ref(), "co_activated").await,
        0,
        "no partial edge"
    );
    assert_eq!(
        count(exec.as_ref(), "memory_cluster").await,
        0,
        "no partial cluster row"
    );

    // With the constraint removed the same batch applies as one unit.
    exec.execute("REMOVE INDEX IF EXISTS t13_access_uniq ON TABLE memory_access;")
        .await
        .expect("drop index");
    let report = flush_buffer_batch(exec.as_ref(), DIM, &broken)
        .await
        .expect("flush after drop");
    assert_eq!(report.accesses, 2);
    assert_eq!(count(exec.as_ref(), "memory_access").await, 2);
    assert_eq!(count(exec.as_ref(), "co_activated").await, 1);
    assert_eq!(count(exec.as_ref(), "memory_cluster").await, 1);

    drop_scratch(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 5. synapse state on both epistemic edge tables
// ---------------------------------------------------------------------------

#[tokio::test]
async fn synapse_state_roundtrip_on_both_edge_tables() {
    const DIM: usize = 8;
    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };
    for key in ["t13_a", "t13_b"] {
        let id = format!("memory:⟨{key}⟩");
        seed_memory(exec.as_ref(), &id, key).await;
    }
    // derived_from memory → memory (the union includes memory, C8).
    exec.execute("RELATE memory:⟨t13_a⟩->derived_from->memory:⟨t13_b⟩;")
        .await
        .expect("relate derived_from");
    let missing = co_activated_edge_id("memory:⟨t13_a⟩", "memory:⟨t13_b⟩");
    assert!(
        !update_synapse(exec.as_ref(), &missing, &SynapseState::default())
            .await
            .expect("missing edge"),
        "a missing edge is not an error, it just does not apply"
    );

    // Update the real derived_from edge id: resolve it from the DB.
    let derived = exec
        .select_value_ids("SELECT VALUE id FROM derived_from;")
        .await
        .expect("ids")
        .first()
        .cloned()
        .expect("derived_from edge");
    assert!(update_synapse(
        exec.as_ref(),
        &derived,
        &SynapseState {
            synaptic_weight: Some(F64(1.6)),
            glial_trace: Some(F64(0.4)),
            coactivation_count: Some(I64(5)),
            last_coactivated_at: None,
            last_session_key: Some("session-9".to_string()),
        },
    )
    .await
    .expect("update derived_from"));
    let loaded = load_synapse(exec.as_ref(), &derived)
        .await
        .expect("load")
        .expect("edge");
    assert!((loaded.synaptic_weight.expect("w").0 - 1.6).abs() < 1e-6);
    assert_eq!(loaded.coactivation_count.expect("c").0, 5);
    assert_eq!(loaded.last_session_key.as_deref(), Some("session-9"));

    // A co_activated edge too, and a non-edge table is refused.
    let state = SynapseState::default();
    let co = relate_co_activated(exec.as_ref(), "memory:⟨t13_a⟩", "memory:⟨t13_b⟩", &state)
        .await
        .expect("relate");
    assert!(update_synapse(exec.as_ref(), &co, &state)
        .await
        .expect("update co"));
    assert!(update_synapse(exec.as_ref(), "memory:⟨t13_a⟩", &state)
        .await
        .is_err());

    drop_scratch(exec.as_ref(), &db_name).await;
}

/// WQ-9 T3.1: the co-activation and decay math round-trips through a real
/// `co_activated` edge (new session `+0.25`, same session `+0.05`, weight
/// floor after a long decay).
#[tokio::test]
async fn t31_coactivation_and_decay_math_roundtrip() {
    const DIM: usize = 8;
    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };
    let a = "memory:t31_a";
    let b = "memory:t31_b";
    seed_memory(exec.as_ref(), a, "a").await;
    seed_memory(exec.as_ref(), b, "b").await;

    let now = chrono::Utc::now();
    let first = synapse::coactivated(&SynapseState::default(), Some("s1"), now);
    let id = relate_co_activated(exec.as_ref(), a, b, &first)
        .await
        .expect("relate");
    let loaded = load_synapse(exec.as_ref(), &id)
        .await
        .expect("load")
        .expect("edge");
    assert_eq!(loaded.coactivation_count.map(|v| v.0), Some(2));
    assert!((loaded.glial_trace.map(|v| v.0).unwrap() - 0.25).abs() < 1e-6);
    assert_eq!(loaded.last_session_key.as_deref(), Some("s1"));

    let second = synapse::coactivated(&loaded, Some("s2"), now + chrono::Duration::seconds(1));
    assert!(update_synapse(exec.as_ref(), &id, &second)
        .await
        .expect("update"));
    let loaded = load_synapse(exec.as_ref(), &id)
        .await
        .expect("load")
        .expect("edge");
    assert_eq!(loaded.coactivation_count.map(|v| v.0), Some(3));
    assert!((loaded.glial_trace.map(|v| v.0).unwrap() - 0.50).abs() < 1e-6);
    assert_eq!(loaded.last_session_key.as_deref(), Some("s2"));

    let decayed = synapse::decayed(&loaded, 10_000.0);
    assert!(update_synapse(exec.as_ref(), &id, &decayed)
        .await
        .expect("decay update"));
    let loaded = load_synapse(exec.as_ref(), &id)
        .await
        .expect("load")
        .expect("edge");
    assert!(
        (loaded.synaptic_weight.map(|v| v.0).unwrap() - synapse::SYNAPTIC_WEIGHT_MIN).abs() < 1e-6
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 6. spreading prefetch: bounded, membership, self-edges, kinds
// ---------------------------------------------------------------------------

#[tokio::test]
async fn spreading_edges_are_bounded_to_the_active_window() {
    const DIM: usize = 8;
    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };
    for key in ["t13_cand", "t13_act1", "t13_act2", "t13_other"] {
        let id = format!("memory:⟨{key}⟩");
        seed_memory(exec.as_ref(), &id, key).await;
    }
    let candidate = "memory:⟨t13_cand⟩";
    let act1 = "memory:⟨t13_act1⟩";
    let act2 = "memory:⟨t13_act2⟩";
    let other = "memory:⟨t13_other⟩";

    let state = SynapseState::default();
    relate_co_activated(exec.as_ref(), candidate, act1, &state)
        .await
        .expect("edge 1");
    relate_co_activated(exec.as_ref(), candidate, act2, &state)
        .await
        .expect("edge 2");
    // Not in the active window: never returned.
    relate_co_activated(exec.as_ref(), candidate, other, &state)
        .await
        .expect("edge 3");
    // Self-edge: dropped by the read.
    relate_co_activated(exec.as_ref(), candidate, candidate, &state)
        .await
        .expect("self edge");
    // derived_from edge (memory → memory) with an explicit state.
    exec.smart_query(
        "RELATE memory:⟨t13_cand⟩->derived_from->memory:⟨t13_act1⟩ \
         SET synaptic_weight = $w, glial_trace = $g;",
        Vars::from([
            ("w".to_string(), Value::from_t(1.3)),
            ("g".to_string(), Value::from_t(0.4)),
        ]),
    )
    .await
    .expect("derived_from edge");

    let candidates = vec![candidate.to_string()];
    let active = vec![act1.to_string(), act2.to_string()];
    let mut edges = load_edges_for_spreading(exec.as_ref(), &candidates, &active)
        .await
        .expect("spreading");
    edges.sort_by(|left, right| (left.kind, &left.to).cmp(&(right.kind, &right.to)));
    assert_eq!(
        edges.len(),
        3,
        "two co_activated + one derived_from: {edges:?}"
    );
    let kinds: BTreeSet<&str> = edges.iter().map(|edge| edge.kind).collect();
    assert!(kinds.contains("co_activated"));
    assert!(kinds.contains("derived_from"));
    for edge in &edges {
        assert_eq!(
            plain_record_id(&edge.from),
            plain_record_id(candidate),
            "in is the candidate memory"
        );
        assert!(
            plain_record_id(&edge.to) == plain_record_id(act1)
                || plain_record_id(&edge.to) == plain_record_id(act2),
            "only active targets: {edge:?}"
        );
        assert_ne!(edge.from, edge.to, "self-edges are excluded");
    }
    let derived = edges
        .iter()
        .find(|edge| edge.kind == "derived_from")
        .expect("derived edge");
    assert!((derived.synaptic_weight - 1.3).abs() < 1e-6);
    assert!((derived.glial_trace - 0.4).abs() < 1e-6);

    // Empty windows short-circuit without SQL.
    assert!(load_edges_for_spreading(exec.as_ref(), &[], &active)
        .await
        .expect("empty")
        .is_empty());
    assert!(load_edges_for_spreading(exec.as_ref(), &candidates, &[])
        .await
        .expect("empty")
        .is_empty());

    // A window carrying an array record id (file_chunk) cannot bind the `out`
    // filter, so the whole window falls back to the Rust filter and still
    // returns only the active targets.
    let array_window = vec![
        act1.to_string(),
        "file_chunk:[repo:⟨t13_proj⟩, 'src/a.rs', 1]".to_string(),
    ];
    let mut array_edges = load_edges_for_spreading(exec.as_ref(), &candidates, &array_window)
        .await
        .expect("array window");
    array_edges.sort_by(|left, right| (left.kind, &left.to).cmp(&(right.kind, &right.to)));
    assert_eq!(array_edges.len(), 2, "both edges to act1: {array_edges:?}");
    for edge in &array_edges {
        assert_eq!(plain_record_id(&edge.to), plain_record_id(act1));
    }

    // Hostile ids are refused before SQL.
    assert!(load_edges_for_spreading(
        exec.as_ref(),
        &["memory:⟨x⟩; DELETE memory;".to_string()],
        &active
    )
    .await
    .is_err());

    drop_scratch(exec.as_ref(), &db_name).await;
}

// ---------------------------------------------------------------------------
// 7. p95 of the 1k-edge / cluster operations (spec: <5 ms per 1k)
// ---------------------------------------------------------------------------

fn p95(samples: &mut [Duration]) -> Duration {
    assert!(!samples.is_empty());
    samples.sort();
    let index = ((samples.len() as f64 * 0.95).ceil() as usize).saturating_sub(1);
    samples[index.min(samples.len() - 1)]
}

fn ms(value: Duration) -> f64 {
    value.as_secs_f64() * 1000.0
}

#[tokio::test]
async fn p95_of_one_thousand_edge_and_cluster_operations() {
    // Realistic default dimension (the repository never assumes it).
    const DIM: usize = 768;
    const CANDIDATES: usize = 50;
    const ACTIVE: usize = 50;
    const EDGES: usize = 1_000;
    const RUNS: usize = 25;

    let Some((exec, db_name)) = connect_scratch(DIM).await else {
        return;
    };
    let mut candidates = Vec::new();
    for index in 0..CANDIDATES {
        candidates.push(format!("memory:⟨t13_cand_{index:02}⟩"));
    }
    let mut active = Vec::new();
    for index in 0..ACTIVE {
        active.push(format!("memory:⟨t13_act_{index:02}⟩"));
    }
    for key in candidates.iter().chain(active.iter()) {
        seed_memory(exec.as_ref(), key, key).await;
    }

    // Cluster writes at K=1 and K=16 (dim 768): the flat K×dim array is the
    // spec's shape, and SurrealDB 4.0 pays a super-linear record-rewrite cost
    // for large array fields (measured below, reported in the evidence doc).
    async fn cluster_write_p95(
        exec: &dyn Executor,
        key: &ClusterKey,
        slots: usize,
        runs: usize,
    ) -> Duration {
        let mut cluster = ClusterUpsert::new(key.clone());
        cluster.slots = (0..slots)
            .map(|slot| vec![0.01 * slot as f32; DIM])
            .collect();
        cluster.slot_weights = vec![1.0; slots];
        cluster.momentum_vec = vec![0.005; DIM];
        cluster.member_count = 42;
        let mut samples = Vec::with_capacity(runs);
        for _ in 0..runs {
            let started = Instant::now();
            upsert_cluster(exec, DIM, &cluster, ClusterExpect::Any)
                .await
                .expect("upsert")
                .expect("applied");
            samples.push(started.elapsed());
        }
        p95(&mut samples)
    }

    let key = cluster_key();
    let upsert_k1 = cluster_write_p95(exec.as_ref(), &key, 1, RUNS).await;
    let upsert_k16 = cluster_write_p95(exec.as_ref(), &key, 16, RUNS).await;

    let mut load_ms = Vec::new();
    for _ in 0..RUNS {
        let started = Instant::now();
        load_cluster(exec.as_ref(), &key.record_id(), DIM)
            .await
            .expect("load")
            .expect("row");
        load_ms.push(started.elapsed());
    }

    // Seed 1k distinct co_activated edges through the batched flush (256/batch).
    let mut edges = Vec::new();
    for index in 0..EDGES {
        edges.push(SynapseEvent {
            from: candidates[index % CANDIDATES].clone(),
            to: active[(index / CANDIDATES) % ACTIVE].clone(),
            state: SynapseState::default(),
            last_decay_at: None,
        });
    }
    let mut flush_ms = Vec::new();
    let flush_started = Instant::now();
    for chunk in edges.chunks(256) {
        let batch = BufferBatch {
            accesses: Vec::new(),
            synapses: chunk.to_vec(),
            clusters: Vec::new(),
        };
        let started = Instant::now();
        flush_buffer_batch(exec.as_ref(), DIM, &batch)
            .await
            .expect("flush edges");
        flush_ms.push(started.elapsed());
    }
    let flush_total = flush_started.elapsed();
    let stored = count(exec.as_ref(), "co_activated").await;
    assert_eq!(stored, EDGES as i64, "1k distinct edges stored");

    // Spreading prefetch over the 1k-edge graph: the worst case (every edge
    // lands in the active window) and the realistic one (one target per
    // candidate).
    let mut spread_worst = Vec::new();
    let mut worst_len = 0;
    for _ in 0..RUNS {
        let started = Instant::now();
        let found = load_edges_for_spreading(exec.as_ref(), &candidates, &active)
            .await
            .expect("spreading");
        worst_len = found.len();
        spread_worst.push(started.elapsed());
    }
    assert_eq!(worst_len, EDGES, "the worst case returns every edge");

    let realistic_active: Vec<String> = active.iter().take(1).cloned().collect();
    let mut spread_real = Vec::new();
    let mut real_len = 0;
    for _ in 0..RUNS {
        let started = Instant::now();
        let found = load_edges_for_spreading(exec.as_ref(), &candidates, &realistic_active)
            .await
            .expect("spreading");
        real_len = found.len();
        spread_real.push(started.elapsed());
    }
    assert!(real_len > 0, "the realistic window returns edges");

    let load_p95 = p95(&mut load_ms);
    let spread_worst_p95 = p95(&mut spread_worst);
    let spread_real_p95 = p95(&mut spread_real);
    let flush_p95 = p95(&mut flush_ms);
    eprintln!(
        "T3.3 p95 (dim {DIM}, {stored} co_activated edges, {} runs):\n  \
         upsert_cluster K=1   (one slot row)       p95 = {:.3} ms\n  \
         upsert_cluster K=16  (16 slot rows)       p95 = {:.3} ms\n  \
         load_cluster K=16                        p95 = {:.3} ms\n  \
         load_edges_for_spreading worst ({worst_len} edges) p95 = {:.3} ms\n  \
         load_edges_for_spreading real  ({real_len} edges)  p95 = {:.3} ms\n  \
         flush_buffer_batch 256 edges             p95 = {:.3} ms (1k edges {:.3} ms)",
        RUNS,
        ms(upsert_k1),
        ms(upsert_k16),
        ms(load_p95),
        ms(spread_worst_p95),
        ms(spread_real_p95),
        ms(flush_p95),
        ms(flush_total)
    );

    // This suite runs in a debug build, so the assertions are regression
    // ceilings; the release numbers and the <5 ms target comparison are in
    // the T1.3 evidence document.
    assert!(
        ms(spread_real_p95) < 100.0,
        "spreading p95 {:.3} ms",
        ms(spread_real_p95)
    );
    assert!(
        ms(spread_worst_p95) < 200.0,
        "spreading p95 {:.3} ms",
        ms(spread_worst_p95)
    );
    assert!(
        ms(load_p95) < 200.0,
        "cluster load p95 {:.3} ms",
        ms(load_p95)
    );
    assert!(
        ms(upsert_k1) < 500.0,
        "K=1 upsert p95 {:.3} ms",
        ms(upsert_k1)
    );

    drop_scratch(exec.as_ref(), &db_name).await;
}
