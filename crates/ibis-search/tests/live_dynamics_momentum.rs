//! Live momentum persistence (WQ-9 `T2.3`): the integrated momentum vector
//! and accumulator survive the T1.3 cluster round-trip, and a coherent burst
//! crosses the reflection gate.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). The test creates its own scratch database, runs the DDL at
//! `DIM = 8` (the codec, not the model, is under test) and drops it at the
//! end. When the server is unreachable the test skips unless
//! `IBIS_LIVE_REQUIRED=1`.

use std::sync::{Arc, Mutex};

use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;

use ibis_search::memory::dynamics::repo::{load_cluster, mutate_cluster, ClusterKey, ClusterState};
use ibis_search::memory::dynamics::surprise::update_fast_weights_with_momentum;
use ibis_search::memory::dynamics::DynamicsSettings;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 8;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq9t23_{}", uuid::Uuid::new_v4().simple());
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

fn cluster_key() -> ClusterKey {
    ClusterKey::new(
        "wq9t23_proj",
        "team",
        "memory",
        "memory:wq9t23_proj:team:src:decision",
    )
    .with_repo_id("repo:⟨wq9t23_proj⟩")
}

#[tokio::test]
async fn momentum_roundtrips_and_a_coherent_burst_reflects() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let key = cluster_key();
    let settings = DynamicsSettings::default();
    let mut fast = settings.fast_weights.clone();
    // K=1 keeps the events on the known slot (the residual stays directional);
    // the slot count is not what this test measures.
    fast.slots = 1;

    let seed = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let seeded = Arc::new(Mutex::new(None));
    let seeded_ref = seeded.clone();
    let seed_for_closure = seed.clone();
    let settings_for_closure = settings.clone();
    let fast_for_closure = fast.clone();
    mutate_cluster(exec.as_ref(), DIM, &key, move |state: &mut ClusterState| {
        let outcome = update_fast_weights_with_momentum(
            state,
            &seed_for_closure,
            None,
            None,
            0.0,
            0.0,
            &fast_for_closure,
            &settings_for_closure.surprise,
            &settings_for_closure.momentum,
            &settings_for_closure.top_down,
            false,
        )?;
        *seeded_ref.lock().expect("seed lock") = Some(outcome);
        Ok(())
    })
    .await
    .expect("seed write");
    assert!(
        seeded
            .lock()
            .expect("seed outcome")
            .as_ref()
            .expect("seed")
            .fast
            .seeded
    );

    let mut reflected = false;
    let mut last_momentum = 0.0;
    for _ in 0..16 {
        let embedding = vec![1.0f32, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let outcome_cell = Arc::new(Mutex::new(None));
        let outcome_ref = outcome_cell.clone();
        let settings_for_closure = settings.clone();
        let fast_for_closure = fast.clone();
        mutate_cluster(exec.as_ref(), DIM, &key, move |state: &mut ClusterState| {
            let outcome = update_fast_weights_with_momentum(
                state,
                &embedding,
                Some(1.0),
                None,
                0.0,
                0.0,
                &fast_for_closure,
                &settings_for_closure.surprise,
                &settings_for_closure.momentum,
                &settings_for_closure.top_down,
                false,
            )?;
            *outcome_ref.lock().expect("outcome lock") = Some(outcome);
            Ok(())
        })
        .await
        .expect("coherent event write");
        let outcome = outcome_cell
            .lock()
            .expect("outcome")
            .clone()
            .expect("momentum outcome");
        let momentum = outcome.momentum.expect("integrated momentum");
        last_momentum = momentum.momentum_acc;
        reflected |= momentum.reflection;
    }
    assert!(
        last_momentum > 0.65,
        "the coherent burst must reach the momentum gate: {last_momentum}"
    );
    assert!(reflected, "the reflection gate must fire");

    let loaded = load_cluster(exec.as_ref(), &key.record_id(), DIM)
        .await
        .expect("load cluster")
        .expect("cluster row");
    assert_eq!(loaded.slots.len(), 1);
    assert_eq!(loaded.slot_weights.len(), 1);
    assert_eq!(
        loaded.momentum_vec.len(),
        DIM,
        "M_t is persisted at the store dimension"
    );
    assert!(loaded.momentum_vec.iter().all(|value| value.is_finite()));
    assert!(loaded.momentum_acc.is_finite() && loaded.momentum_acc > 0.65);
    assert_eq!(loaded.member_count, 16);

    // A second client sees the same momentum state (nothing lives only in the
    // first process).
    let second = SurrealDbExecutor::connect(
        &std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string()),
        NS,
        &db_name,
        "root",
        "root",
    )
    .await
    .expect("second client");
    let reread = load_cluster(&second, &key.record_id(), DIM)
        .await
        .expect("second load")
        .expect("second row");
    assert_eq!(reread.momentum_vec, loaded.momentum_vec);
    assert_eq!(reread.momentum_acc, loaded.momentum_acc);

    drop_scratch(exec.as_ref(), &db_name).await;
}
