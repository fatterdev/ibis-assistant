//! Live fast-weight persistence (WQ-9 `T2.2`): the pure Delta Rule state is
//! written through the T1.3 cluster repository and read back at the store's
//! effective dimension.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). The test creates its own scratch database, runs the DDL at
//! `DIM = 8` (small on purpose: the codec, not the model, is under test) and
//! drops it at the end. When the server is unreachable the test skips unless
//! `IBIS_LIVE_REQUIRED=1`.

use std::sync::{Arc, Mutex};

use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;

use ibis_search::memory::dynamics::repo::{load_cluster, mutate_cluster, ClusterKey, ClusterState};
use ibis_search::memory::dynamics::surprise::update_fast_weights;
use ibis_search::memory::dynamics::DynamicsSettings;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 8;

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq9t22_{}", uuid::Uuid::new_v4().simple());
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
        "wq9t22_proj",
        "team",
        "memory",
        "memory:wq9t22_proj:team:src:decision",
    )
    .with_repo_id("repo:⟨wq9t22_proj⟩")
}

/// Deterministic LCG + Box-Muller: the mixed stream is identical on every run.
struct Lcg(u32);

impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(self.0) / 4_294_967_296.0
    }

    fn gaussian(&mut self) -> f64 {
        let u = self.next().max(1e-12);
        let v = self.next();
        (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
    }
}

fn event(topic: usize, rng: &mut Lcg) -> Vec<f32> {
    let mut values = vec![0.0f64; DIM];
    values[topic] = 1.0;
    for value in &mut values {
        *value += 0.1 * rng.gaussian();
    }
    values.iter().map(|value| *value as f32).collect()
}

#[tokio::test]
async fn fast_weights_roundtrip_through_the_cluster_repository() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let key = cluster_key();
    let settings = DynamicsSettings::default();

    // First event: seed the cluster, no gate, member_count stays 0.
    let seed = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let seeded = Arc::new(Mutex::new(None));
    let seeded_ref = seeded.clone();
    let seed_for_closure = seed.clone();
    let settings_for_closure = settings.clone();
    mutate_cluster(exec.as_ref(), DIM, &key, move |state: &mut ClusterState| {
        let outcome = update_fast_weights(
            state,
            &seed_for_closure,
            None,
            None,
            &settings_for_closure.fast_weights,
            &settings_for_closure.surprise,
            None,
            false,
        )?;
        *seeded_ref.lock().expect("seed lock") = Some(outcome);
        Ok(())
    })
    .await
    .expect("seed write");

    let outcome = seeded.lock().expect("seed outcome").clone().expect("seed");
    assert!(outcome.seeded, "the first event seeds the cluster");
    assert_eq!(outcome.threshold, None, "no gate on the seed");
    let loaded = load_cluster(exec.as_ref(), &key.record_id(), DIM)
        .await
        .expect("load seeded cluster")
        .expect("seeded row");
    assert_eq!(loaded.slots.len(), 1);
    assert_eq!(loaded.slot_weights, vec![1.0]);
    assert_eq!(loaded.member_count, 0, "the seed is not a Welford member");
    assert_eq!(loaded.slots[0].len(), DIM);

    // 40 mixed events over two topics: the state is persisted on every step.
    let mut rng = Lcg(42);
    for step in 0..40 {
        let embedding = event(step % 2, &mut rng);
        let settings_for_closure = settings.clone();
        mutate_cluster(exec.as_ref(), DIM, &key, move |state: &mut ClusterState| {
            update_fast_weights(
                state,
                &embedding,
                Some(0.2),
                None,
                &settings_for_closure.fast_weights,
                &settings_for_closure.surprise,
                None,
                false,
            )?;
            Ok(())
        })
        .await
        .expect("mixed event write");
    }

    let loaded = load_cluster(exec.as_ref(), &key.record_id(), DIM)
        .await
        .expect("load mixed cluster")
        .expect("mixed row");
    assert_eq!(loaded.slots.len(), 2, "two topics allocate two slots");
    assert_eq!(loaded.slot_weights.len(), 2);
    assert_eq!(loaded.member_count, 40);
    assert!(loaded.surprise_mean > 0.0 && loaded.surprise_mean <= 1.0);
    assert!(loaded.surprise_m2 >= 0.0);
    assert!(loaded.slots.iter().flatten().all(|value| value.is_finite()));
    assert!(loaded
        .slot_weights
        .iter()
        .all(|value| value.is_finite() && *value >= 0.0 && *value <= 1.0));

    // A second client reads the same slot state (no in-memory-only state).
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
    assert_eq!(reread.slots, loaded.slots);
    assert_eq!(reread.member_count, loaded.member_count);

    drop_scratch(exec.as_ref(), &db_name).await;
}
