//! Live invariance promotion (`T4.1`): kind/store writer defaults, the
//! medium → slow promotion matrix, pinned/slow safety and a real
//! `memory_add` round-trip.
//!
//! Sidecar: `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`,
//! root/root). Skips gracefully when unreachable unless `IBIS_LIVE_REQUIRED=1`.

use std::sync::Arc;

use ibis_core::config::{MemoryDynamicsConfig, MemoryDynamicsPromotionConfig};
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::dynamics::DynamicsSettings;
use ibis_search::SearchService;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t41_{}", uuid::Uuid::new_v4().simple());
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

async fn cleanup(exec: &Arc<dyn Executor>, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn service(exec: Arc<dyn Executor>) -> SearchService {
    let mut service = SearchService::new(Some(exec), None);
    service.dynamics = DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: "enforce".to_string(),
        promotion: MemoryDynamicsPromotionConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    });
    service
}

async fn scalar(exec: &dyn Executor, sql: &str) -> Option<String> {
    let outcome = exec.execute(sql).await.expect("query");
    let rows = ibis_search::rows::normalize_rows(&outcome).unwrap_or_default();
    let row = ibis_search::rows::object_rows(&rows).into_iter().next()?;
    Some(ibis_search::rows::scalar_string(ibis_search::rows::field(
        row, "v",
    )))
}

fn memory_params(kind: &str, content: &str) -> AddMemoryParams {
    let mut embedding = vec![0.0; 8];
    embedding[0] = 1.0;
    AddMemoryParams {
        project_name: "repo:⟨golden⟩".to_string(),
        kind: kind.to_string(),
        content: content.to_string(),
        confidence: Some(0.9),
        embedding,
        dynamics: false,
        ..Default::default()
    }
}

async fn seed_promotion_matrix(exec: &dyn Executor) {
    let sql = r#"
        CREATE repo:⟨golden⟩ SET label = 'golden';
        CREATE memory:promote SET kind = 'decision', content = 'promote me',
            status = 'current', memory_tier = 'medium', confidence = 0.9,
            residual_surprise = 0.2, access_count = 4, relevance_weight = 1.0,
            decay_rate = 0.02, pinned = false, created_at = time::now() - 30d;
        CREATE memory:keep_kind SET kind = 'fact', content = 'fact stays medium',
            status = 'current', memory_tier = 'medium', confidence = 0.9,
            residual_surprise = 0.2, access_count = 4, relevance_weight = 1.0,
            decay_rate = 0.02, pinned = false, created_at = time::now() - 30d;
        CREATE memory:keep_conf SET kind = 'decision', content = 'low confidence',
            status = 'current', memory_tier = 'medium', confidence = 0.4,
            residual_surprise = 0.2, access_count = 4, relevance_weight = 1.0,
            decay_rate = 0.02, pinned = false, project = repo:⟨golden⟩,
            created_at = time::now() - 30d;
        CREATE memory:keep_surprise SET kind = 'decision', content = 'too surprising',
            status = 'current', memory_tier = 'medium', confidence = 0.9,
            residual_surprise = 0.5, access_count = 4, relevance_weight = 1.0,
            decay_rate = 0.02, pinned = false, created_at = time::now() - 30d;
        CREATE memory:keep_anchors SET kind = 'decision', content = 'one anchor only',
            status = 'current', memory_tier = 'medium', confidence = 0.9,
            residual_surprise = 0.2, access_count = 0, relevance_weight = 1.0,
            decay_rate = 0.02, pinned = false, created_at = time::now() - 30d;
        CREATE memory:keep_pinned SET kind = 'decision', content = 'pinned invariant',
            status = 'current', memory_tier = 'medium', confidence = 0.9,
            residual_surprise = 0.2, access_count = 4, relevance_weight = 1.0,
            decay_rate = 0.02, pinned = true, created_at = time::now() - 30d;
        CREATE memory:keep_slow SET kind = 'decision', content = 'already slow',
            status = 'current', memory_tier = 'slow', confidence = 0.9,
            residual_surprise = 0.2, access_count = 4, relevance_weight = 1.0,
            decay_rate = 0.002, pinned = false, created_at = time::now() - 30d;
        CREATE memory:anchor_a SET kind = 'fact', content = 'anchor a', status = 'current';
        CREATE memory:anchor_b SET kind = 'fact', content = 'anchor b', status = 'current';
        RELATE memory:promote->derived_from->memory:anchor_a SET glial_trace = 0.6;
        RELATE memory:promote->derived_from->memory:anchor_b SET glial_trace = 0.6;
        CREATE memory_access SET memory = memory:promote, session_key = 's1', channel = 'vector';
        CREATE memory_access SET memory = memory:promote, session_key = 's2', channel = 'vector';
        CREATE memory_access SET memory = memory:keep_kind, session_key = 's1', channel = 'vector';
        CREATE memory_access SET memory = memory:keep_kind, session_key = 's2', channel = 'vector';
        RELATE memory:keep_kind->derived_from->memory:anchor_a SET glial_trace = 0.6;
        RELATE memory:keep_kind->derived_from->memory:anchor_b SET glial_trace = 0.6;
        CREATE memory_access SET memory = memory:keep_conf, session_key = 's1', channel = 'vector';
        CREATE memory_access SET memory = memory:keep_conf, session_key = 's2', channel = 'vector';
        RELATE memory:keep_conf->derived_from->memory:anchor_a SET glial_trace = 0.6;
        RELATE memory:keep_conf->derived_from->memory:anchor_b SET glial_trace = 0.6;
        CREATE memory_access SET memory = memory:keep_surprise, session_key = 's1', channel = 'vector';
        CREATE memory_access SET memory = memory:keep_surprise, session_key = 's2', channel = 'vector';
        RELATE memory:keep_surprise->derived_from->memory:anchor_a SET glial_trace = 0.6;
        RELATE memory:keep_surprise->derived_from->memory:anchor_b SET glial_trace = 0.6;
        RELATE memory:keep_anchors->derived_from->memory:anchor_a SET glial_trace = 0.6;
        CREATE memory_access SET memory = memory:keep_anchors, session_key = 's1', channel = 'vector';
        CREATE memory_access SET memory = memory:keep_anchors, session_key = 's2', channel = 'vector';
        CREATE memory_access SET memory = memory:keep_pinned, session_key = 's1', channel = 'vector';
        CREATE memory_access SET memory = memory:keep_pinned, session_key = 's2', channel = 'vector';
        RELATE memory:keep_pinned->derived_from->memory:anchor_a SET glial_trace = 0.6;
        RELATE memory:keep_pinned->derived_from->memory:anchor_b SET glial_trace = 0.6;
        CREATE memory_access SET memory = memory:keep_slow, session_key = 's1', channel = 'vector';
        CREATE memory_access SET memory = memory:keep_slow, session_key = 's2', channel = 'vector';
        RELATE memory:keep_slow->derived_from->memory:anchor_a SET glial_trace = 0.6;
        RELATE memory:keep_slow->derived_from->memory:anchor_b SET glial_trace = 0.6;
    "#;
    exec.smart_query(sql, Vars::new()).await.expect("seed");
}

#[tokio::test]
async fn writer_defaults_follow_the_kind() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());

    let mut observation = memory_params("observation", "raw observation");
    observation.confidence = Some(0.5);
    let mut rule = memory_params("rule", "a durable rule");
    let mut constraint = memory_params("constraint", "a durable constraint");
    let mut decision = memory_params("decision", "a durable decision");
    let observation_id = service
        .add_memory(&ibis_search::ActorContext::LOCAL, &mut observation)
        .await
        .expect("add observation");
    let rule_id = service
        .add_memory(&ibis_search::ActorContext::LOCAL, &mut rule)
        .await
        .expect("add rule");
    let constraint_id = service
        .add_memory(&ibis_search::ActorContext::LOCAL, &mut constraint)
        .await
        .expect("add constraint");
    let decision_id = service
        .add_memory(&ibis_search::ActorContext::LOCAL, &mut decision)
        .await
        .expect("add decision");

    for (id, tier, pinned, decay) in [
        (observation_id, "fast", "false", "0.1"),
        (rule_id, "slow", "true", "0.002"),
        (constraint_id, "slow", "true", "0.002"),
        (decision_id, "medium", "false", "0.02"),
    ] {
        assert_eq!(
            scalar(
                exec.as_ref(),
                &format!("SELECT memory_tier AS v FROM {id};")
            )
            .await
            .as_deref(),
            Some(tier),
            "tier for {id}"
        );
        assert_eq!(
            scalar(exec.as_ref(), &format!("SELECT pinned AS v FROM {id};"))
                .await
                .as_deref(),
            Some(pinned),
            "pinned for {id}"
        );
        let actual = scalar(exec.as_ref(), &format!("SELECT decay_rate AS v FROM {id};"))
            .await
            .expect("decay")
            .parse::<f64>()
            .expect("decay number");
        assert!(
            (actual - decay.parse::<f64>().expect("expected decay")).abs() < 1e-9,
            "decay for {id}: {actual}"
        );
    }

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn promotion_promotes_only_the_invariant_candidate() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    seed_promotion_matrix(exec.as_ref()).await;
    let service = service(exec.clone());

    let report = service.promotion_pass(500).await.expect("promotion pass");
    assert_eq!(report.scanned, 5, "{report:?}");
    assert_eq!(report.promoted, 1, "{report:?}");
    assert_eq!(report.pinned, 1, "{report:?}");
    assert_eq!(report.low_confidence, 1, "{report:?}");
    assert_eq!(report.residual_surprise, 1, "{report:?}");
    assert_eq!(report.not_enough_anchors, 1, "{report:?}");
    // WQ-13 C2: the low-confidence row is the tense case; it is recorded as
    // one abstention task and is not promoted.
    assert_eq!(report.tense_tasks.len(), 1, "{report:?}");
    assert_eq!(report.tense_tasks[0].memory_id, "memory:keep_conf");
    assert_eq!(report.tense_tasks[0].subject, "promotion:memory:keep_conf");
    assert_eq!(report.tense_tasks[0].policy, "task");
    assert_eq!(report.tense_tasks[0].project, "repo:golden");

    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT memory_tier AS v FROM memory:promote;"
        )
        .await
        .as_deref(),
        Some("slow")
    );
    assert_eq!(
        scalar(exec.as_ref(), "SELECT decay_rate AS v FROM memory:promote;")
            .await
            .as_deref(),
        Some("0.002")
    );
    let score = scalar(
        exec.as_ref(),
        "SELECT promotion_score AS v FROM memory:promote;",
    )
    .await
    .expect("score")
    .parse::<f64>()
    .expect("score number");
    assert!((score - 0.945).abs() < 0.01, "invar score {score}");

    for id in [
        "memory:keep_kind",
        "memory:keep_conf",
        "memory:keep_surprise",
        "memory:keep_anchors",
        "memory:keep_pinned",
    ] {
        assert_eq!(
            scalar(
                exec.as_ref(),
                &format!("SELECT memory_tier AS v FROM {id};")
            )
            .await
            .as_deref(),
            Some("medium"),
            "{id} must stay medium"
        );
    }
    assert_eq!(
        scalar(
            exec.as_ref(),
            "SELECT memory_tier AS v FROM memory:keep_slow;"
        )
        .await
        .as_deref(),
        Some("slow"),
        "slow rows are never demoted"
    );

    // Idempotent: the promoted row is no longer a candidate.
    let second = service.promotion_pass(500).await.expect("second pass");
    assert_eq!(second.scanned, 4, "{second:?}");
    assert_eq!(second.promoted, 0, "{second:?}");
    assert_eq!(second.low_confidence, 1, "{second:?}");
    assert_eq!(second.tense_tasks.len(), 1, "{second:?}");

    cleanup(&exec, &db_name).await;
}

/// WQ-13 C2: the defined contradiction (every earlier gate passes, confidence
/// below the threshold, invariance score above it) is the tense case. The
/// pass records one abstention envelope, writes no tier/score/decay, and a
/// second run sees the row again (the task store dedups the task, not the
/// pass).
#[tokio::test]
async fn promotion_tense_case_records_one_abstention_and_keeps_the_tier() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let sql = r#"
        CREATE repo:⟨golden⟩ SET label = 'golden';
        CREATE memory:tense SET kind = 'decision', content = 'score says promote, confidence says no',
            status = 'current', memory_tier = 'medium', confidence = 0.4,
            residual_surprise = 0.2, access_count = 4, relevance_weight = 1.0,
            decay_rate = 0.02, pinned = false, project = repo:⟨golden⟩,
            created_at = time::now() - 30d;
        CREATE memory:tense_anchor_a SET kind = 'fact', content = 'a', status = 'current';
        CREATE memory:tense_anchor_b SET kind = 'fact', content = 'b', status = 'current';
        RELATE memory:tense->derived_from->memory:tense_anchor_a SET glial_trace = 0.6;
        RELATE memory:tense->derived_from->memory:tense_anchor_b SET glial_trace = 0.6;
        CREATE memory_access SET memory = memory:tense, session_key = 's1', channel = 'vector';
        CREATE memory_access SET memory = memory:tense, session_key = 's2', channel = 'vector';
    "#;
    exec.smart_query(sql, Vars::new())
        .await
        .expect("seed tense");
    let service = service(exec.clone());

    let report = service.promotion_pass(500).await.expect("promotion pass");
    assert_eq!(report.scanned, 1, "{report:?}");
    assert_eq!(report.promoted, 0, "{report:?}");
    assert_eq!(report.low_confidence, 1, "{report:?}");
    assert_eq!(report.tense_tasks.len(), 1, "{report:?}");
    let envelope = &report.tense_tasks[0];
    assert_eq!(envelope.memory_id, "memory:tense");
    assert_eq!(envelope.subject, "promotion:memory:tense");
    assert_eq!(envelope.policy, "task");
    assert_eq!(envelope.project, "repo:golden");
    let evidence: serde_json::Value =
        serde_json::from_str(&envelope.evidence).expect("evidence json");
    assert_eq!(evidence["gate"], "low_confidence");
    assert_eq!(evidence["tension"], "tense");
    assert!((evidence["score"].as_f64().expect("score") - 0.87).abs() < 1e-9);
    assert!(evidence["evidence"]
        .as_array()
        .expect("evidence array")
        .iter()
        .any(|entry| {
            entry["kind"] == "invar_score" && entry["method"] == "invar_score/§2.3.5"
        }));
    assert!(evidence["undo"]
        .as_str()
        .unwrap_or_default()
        .contains("no tier write"));

    assert_eq!(
        scalar(exec.as_ref(), "SELECT memory_tier AS v FROM memory:tense;")
            .await
            .as_deref(),
        Some("medium"),
        "the tense case must not promote"
    );
    assert_eq!(
        scalar(exec.as_ref(), "SELECT decay_rate AS v FROM memory:tense;")
            .await
            .as_deref(),
        Some("0.02"),
        "the tense case must not rewrite the decay rate"
    );

    let second = service.promotion_pass(500).await.expect("second pass");
    assert_eq!(second.scanned, 1, "{second:?}");
    assert_eq!(second.promoted, 0, "{second:?}");
    assert_eq!(second.low_confidence, 1, "{second:?}");
    assert_eq!(second.tense_tasks.len(), 1, "{second:?}");

    cleanup(&exec, &db_name).await;
}

/// End-to-end reachability: a memory written by the real `memory_add`
/// (confidence 0.9, residual surprise starts at the DDL default 1.0) becomes
/// promotable once the access sweep lowers its residual surprise. T3.5 owns
/// the sweep; this test pins the residual to the sweep's post-five-days value
/// (`0.8^5 = 0.328`) so T4.1 is verified independently.
#[tokio::test]
async fn promotion_reaches_a_memory_written_by_memory_add() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    let mut params = memory_params("decision", "this decision survived several sessions");
    let id = service
        .add_memory(&ibis_search::ActorContext::LOCAL, &mut params)
        .await
        .expect("add memory");

    let anchors = r#"
        CREATE memory:promote_anchor_a SET kind = 'fact', content = 'a', status = 'current';
        CREATE memory:promote_anchor_b SET kind = 'fact', content = 'b', status = 'current';
    "#;
    exec.smart_query(anchors, Vars::new())
        .await
        .expect("anchors");
    let link = format!(
        "RELATE {id}->derived_from->memory:promote_anchor_a SET glial_trace = 0.6;\
         RELATE {id}->derived_from->memory:promote_anchor_b SET glial_trace = 0.6;\
         CREATE memory_access SET memory = {id}, session_key = 's1', channel = 'vector';\
         CREATE memory_access SET memory = {id}, session_key = 's2', channel = 'vector';\
         UPDATE {id} SET residual_surprise = 0.328;"
    );
    exec.smart_query(&link, Vars::new()).await.expect("links");

    let report = service.promotion_pass(500).await.expect("promotion");
    assert_eq!(report.promoted, 1, "{report:?}");
    assert_eq!(
        scalar(
            exec.as_ref(),
            &format!("SELECT memory_tier AS v FROM {id};")
        )
        .await
        .as_deref(),
        Some("slow")
    );
    assert_eq!(
        scalar(exec.as_ref(), &format!("SELECT decay_rate AS v FROM {id};"))
            .await
            .as_deref(),
        Some("0.002")
    );

    cleanup(&exec, &db_name).await;
}
