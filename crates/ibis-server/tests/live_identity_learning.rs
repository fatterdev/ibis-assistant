//! WQ-13 C3 live acceptance: learning/priors from resolved decisions.
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server fails instead of skipping.
//!
//! Covered (C0 §7.5/§9.5, decision-engine §8 and §14.4):
//! - C4 primary: the detector's quiet proposal is recorded; a `claim-id`
//!   resolution that overturns it appends one `LearningEvent`; the priors move
//!   by exactly ±0.05 (clamped); the original detection evidence and the
//!   winning claim's decision/conclusion fields are unchanged; the losing
//!   claim is retired only through the existing C4 supersession; a second
//!   resolution appends a second event and the first record stays
//!   byte-identical; no rule/constant is rewritten;
//! - C5 second: the real `auto` path (a labelled fake judge) records the
//!   deterministic `ambiguous` -> `continued` overturn with a prior move;
//! - undo: the reversal is an appended record (inverse deltas); the original
//!   event stays and the fold returns to the baseline; a second undo replays.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError};
use ibis_core::config::{Config, ProjectConfig};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_db::value::{Object, ToSql, Value};
use ibis_decide::{Confidence, Judgement, ReversibleBy};
use ibis_optimization::tasks::TaskPolicy;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::learning::{
    evidence_digest, learning_memory_id, prior, prior_evidence, read_learning_records,
    reversal_memory_id, CONFLICT_LEARNING_DOMAIN, IDENTITY_LEARNING_DOMAIN, PRIOR_DELTA,
};
use ibis_search::memory::scope::{
    add_membership, create_scope, detect_scope_conflicts, ensure_home_scope, ConflictReport,
    MemberRole, ScopeConflict,
};
use ibis_search::rows;
use ibis_search::search::SearchService;
use ibis_search::ActorContext;
use ibis_server::conflict::{resolve_conflict_task, undo_conflict_resolution, ConflictOutcome};
use ibis_server::identity::{
    undo_identity_decision, ContinuationConclusion, ContinuationJudge, ContinuationJudgeRecord,
    NoProbe,
};
use ibis_server::repo_identity::{
    resolve_repo_identities_with_continuation_and_judge, RepoIdSource,
};
use ibis_server::tasks::{CreateOutcome, DbTaskStore, NewTask, TaskRunner, TaskStore};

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
    let db_name = format!("identity_learning_live_{}", uuid::Uuid::new_v4().simple());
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

async fn query(exec: &Arc<dyn Executor>, sql: &str) -> Vec<Object> {
    let outcome = exec.execute(sql).await.expect("query");
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&rows).into_iter().cloned().collect()
}

fn text(row: &Object, key: &str) -> String {
    rows::scalar_string(rows::field(row, key))
}

async fn create_repo(exec: &Arc<dyn Executor>, label: &str) -> String {
    let id = ibis_db::ids::new_repo_id();
    let mut vars = ibis_db::executor::Vars::new();
    vars.insert("label".into(), Value::from_t(label));
    exec.smart_query(
        &format!("CREATE {id} SET label = $label, status = 'active', created_at = time::now();"),
        vars,
    )
    .await
    .expect("create repo");
    ensure_home_scope(exec.as_ref(), &id)
        .await
        .expect("home scope");
    id
}

async fn add_claim(
    service: &SearchService,
    repo: &str,
    kind: &str,
    title: &str,
    content: &str,
) -> String {
    let details = match kind {
        "decision" => serde_json::json!({"scope": "live-learning"}),
        "constraint" => serde_json::json!({"applies_to": "live-learning"}),
        _ => serde_json::json!({"enforcement": "live-learning"}),
    };
    let mut params = AddMemoryParams {
        project_name: repo.to_string(),
        kind: kind.to_string(),
        title: title.to_string(),
        content: content.to_string(),
        details: Some(details),
        ..Default::default()
    };
    service
        .add_memory(&ActorContext::LOCAL, &mut params)
        .await
        .expect("add claim")
}

fn find<'a>(report: &'a ConflictReport, scope: &str, key: &str) -> &'a ScopeConflict {
    report
        .conflicts
        .iter()
        .find(|conflict| conflict.scope == scope && conflict.key == key)
        .unwrap_or_else(|| panic!("no conflict {scope} {key}"))
}

async fn enqueue(store: &DbTaskStore, conflict: &ScopeConflict) -> String {
    let new = NewTask::conflict_reflection(
        &conflict.scope,
        &conflict.key,
        &conflict.reason(),
        &conflict.evidence_json(),
        "conflict_detection",
    )
    .expect("conflict envelope");
    match store.create_or_get(new).await.expect("enqueue") {
        CreateOutcome::Created(row) | CreateOutcome::Existing(row) => {
            ibis_db::ids::record_id_to_plain(&row.id)
        }
    }
}

async fn task_evidence(store: &DbTaskStore, task_id: &str) -> (String, serde_json::Value) {
    let row = store.get(task_id).await.expect("get").expect("task row");
    let raw = row
        .params
        .as_ref()
        .and_then(|params| params.decision_evidence.clone())
        .expect("decision evidence");
    let parsed = serde_json::from_str(&raw).expect("evidence JSON");
    (raw, parsed)
}

fn without_resolution(evidence: &serde_json::Value) -> serde_json::Value {
    let mut value = evidence.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("resolution");
    }
    value
}

fn row_sql(row: &Object) -> String {
    Value::Object(row.clone()).to_sql()
}

#[tokio::test]
async fn c4_overturn_records_learning_and_moves_priors() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = SearchService::new(Some(exec.clone()), Some(Arc::new(FixedEmbedding)));
    let repo_a = create_repo(&exec, "repo-a").await;
    let repo_b = create_repo(&exec, "repo-b").await;
    let scope = create_scope(exec.as_ref(), "team:learning", "domain")
        .await
        .expect("scope")
        .id;
    add_membership(exec.as_ref(), &repo_a, &scope, MemberRole::Authority)
        .await
        .expect("A authority");
    add_membership(exec.as_ref(), &repo_b, &scope, MemberRole::Member)
        .await
        .expect("B member");

    let claim_a = add_claim(
        &service,
        &repo_a,
        "rule",
        "Use Postgres",
        "Postgres is the authority choice.",
    )
    .await;
    let claim_b = add_claim(
        &service,
        &repo_b,
        "rule",
        "  use   postgres ",
        "Postgres is the local choice.",
    )
    .await;
    let claim_a2 = add_claim(
        &service,
        &repo_a,
        "rule",
        "Cache with Redis",
        "Redis is the authority cache.",
    )
    .await;
    let claim_b2 = add_claim(
        &service,
        &repo_b,
        "rule",
        "cache with redis",
        "Redis is the local cache.",
    )
    .await;

    let report = detect_scope_conflicts(exec.as_ref())
        .await
        .expect("detect conflicts");
    let first = find(&report, &scope, "use postgres");
    let second = find(&report, &scope, "cache with redis");
    assert_eq!(
        first.proposed_winner.as_deref(),
        Some(claim_a.as_str()),
        "D3: the single authority proposes its claim"
    );
    assert_eq!(second.proposed_winner.as_deref(), Some(claim_a2.as_str()));

    let store = DbTaskStore::new(exec.clone());
    let task1 = enqueue(&store, first).await;
    let task2 = enqueue(&store, second).await;

    // The original decision/evidence before any resolution. `proposed` is the
    // detector's quiet conclusion (the authority claim); `chosen` is the claim
    // the human will pick.
    let (_, evidence_before) = task_evidence(&store, &task1).await;
    let proposed_before = query(&exec, &format!("SELECT * FROM {claim_a};")).await;
    let chosen_before = query(&exec, &format!("SELECT * FROM {claim_b};")).await;
    let second_proposed_before = query(&exec, &format!("SELECT * FROM {claim_a2};")).await;
    assert!(
        read_learning_records(exec.as_ref(), CONFLICT_LEARNING_DOMAIN)
            .await
            .expect("records")
            .is_empty()
    );

    // The human overturns the authority proposal: B wins.
    let resolution = resolve_conflict_task(
        &exec,
        &store,
        &task1,
        ConflictOutcome::Claim(claim_b.clone()),
        "the local claim is the truth here",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("resolve");
    assert_eq!(resolution.outcome, claim_b);
    assert!(!resolution.replayed);

    // 1. Exactly one append-only learning record, a decision memory.
    let records = read_learning_records(exec.as_ref(), CONFLICT_LEARNING_DOMAIN)
        .await
        .expect("records");
    assert_eq!(records.len(), 1);
    let record = &records[0];
    let event = record.event.as_ref().expect("the event");
    assert_eq!(event.decision_id, task1);
    assert_eq!(event.domain, CONFLICT_LEARNING_DOMAIN);
    assert_eq!(
        event.subject,
        format!("conflict:{scope}:use postgres"),
        "the subject is the decision subject"
    );
    assert_eq!(event.original_conclusion, claim_a);
    assert_eq!(event.resolved_conclusion, claim_b);
    assert_eq!(
        event.sources,
        vec![
            format!("scope_authority:{repo_a}"),
            "human:tester".to_string()
        ]
    );
    assert_eq!(event.reason, "the local claim is the truth here");
    assert_eq!(event.evidence_digest, evidence_digest(&evidence_before));
    assert!(record.reversal.is_none());
    assert_eq!(record.prior_delta.len(), 4);
    let memory_id = learning_memory_id(&task1).expect("learning id");
    assert_eq!(records.len(), 1);
    let record_row = query(&exec, &format!("SELECT * FROM {memory_id};")).await;
    assert_eq!(text(&record_row[0], "kind"), "decision");
    assert!(text(&record_row[0], "title").starts_with("decision learning:"));
    let details = match rows::field(&record_row[0], "details") {
        Value::Object(details) => details.clone(),
        other => panic!("details is not an object: {other:?}"),
    };
    assert_eq!(
        rows::scalar_string(rows::field(&details, "scope")),
        "learning:conflict"
    );
    assert_eq!(
        rows::scalar_string(rows::field(&details, "record_version")),
        "wq13-c3.1"
    );
    assert!(rows::field(&details, "learning").is_object());
    let delta_rows = rows::row_maps(rows::field(&details, "prior_delta"));
    assert_eq!(delta_rows.len(), 4);
    assert!(delta_rows
        .iter()
        .all(|delta| { rows::numeric_float(rows::field(delta, "delta")).abs() == PRIOR_DELTA }));

    // 2. The priors move by exactly ±0.05, read as a score with provenance.
    let authority_source = format!("scope_authority:{repo_a}");
    let original_prior = prior(
        exec.as_ref(),
        CONFLICT_LEARNING_DOMAIN,
        &authority_source,
        &claim_a,
    )
    .await
    .expect("prior");
    let resolved_prior = prior(
        exec.as_ref(),
        CONFLICT_LEARNING_DOMAIN,
        &authority_source,
        &claim_b,
    )
    .await
    .expect("prior");
    assert!((original_prior - 0.45).abs() < 1e-9, "{original_prior}");
    assert!((resolved_prior - 0.55).abs() < 1e-9, "{resolved_prior}");
    let evidence = prior_evidence(
        exec.as_ref(),
        CONFLICT_LEARNING_DOMAIN,
        &authority_source,
        &claim_a,
        1_700_000_000_000,
    )
    .await
    .expect("prior evidence");
    match evidence.payload {
        ibis_decide::EvidenceValue::Score { value, method } => {
            assert!((value - 0.45).abs() < 1e-9);
            assert_eq!(method, "decision_learning/§8");
        }
        other => panic!("the prior must be a score: {other:?}"),
    }
    assert_eq!(evidence.source, "decision_learning");

    // 3. Original row, precisely: the detection evidence is not rewritten;
    //    the C4 contract appends `resolution`. The proposed (original)
    //    conclusion's decision/conclusion fields are unchanged; only its
    //    status is retired by the existing C4 supersession. The claim the
    //    human chose stays current and byte-identical.
    let (_, evidence_after) = task_evidence(&store, &task1).await;
    assert_eq!(
        without_resolution(&evidence_after),
        evidence_before,
        "the original detection evidence is unchanged (resolution is appended)"
    );
    assert!(evidence_after.get("resolution").is_some());
    assert_eq!(
        evidence_digest(&evidence_after),
        evidence_digest(&evidence_before),
        "the event digest covers the original evidence"
    );
    let proposed_after = query(&exec, &format!("SELECT * FROM {claim_a};")).await;
    assert_eq!(
        text(&proposed_after[0], "status"),
        "superseded",
        "the losing (original-conclusion) claim is retired by supersession"
    );
    for field in ["kind", "title", "content", "details", "project"] {
        assert_eq!(
            rows::field(&proposed_after[0], field).to_sql(),
            rows::field(&proposed_before[0], field).to_sql(),
            "the original-conclusion claim's `{field}` is unchanged"
        );
    }
    let chosen_after = query(&exec, &format!("SELECT * FROM {claim_b};")).await;
    assert_eq!(
        row_sql(&chosen_after[0]),
        row_sql(&chosen_before[0]),
        "the resolved winner's row is byte-identical"
    );

    // 4. A second resolution (a second decision) appends a second event; the
    //    first record is unchanged. No rule/constant is rewritten.
    let resolution2 = resolve_conflict_task(
        &exec,
        &store,
        &task2,
        ConflictOutcome::Claim(claim_b2.clone()),
        "the local cache wins too",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("resolve second");
    assert_eq!(resolution2.outcome, claim_b2);
    let records = read_learning_records(exec.as_ref(), CONFLICT_LEARNING_DOMAIN)
        .await
        .expect("records");
    assert_eq!(
        records.len(),
        2,
        "a second resolution appends a second event"
    );
    assert_eq!(records[0], *record, "the first event record is unchanged");
    let record_row_after = query(&exec, &format!("SELECT * FROM {memory_id};")).await;
    assert_eq!(
        row_sql(&record_row_after[0]),
        row_sql(&record_row[0]),
        "the first learning record is byte-identical after the second resolution"
    );
    let second_event = records[1].event.as_ref().expect("second event");
    assert_eq!(second_event.original_conclusion, claim_a2);
    assert_eq!(second_event.resolved_conclusion, claim_b2);
    assert!(
        (prior(
            exec.as_ref(),
            CONFLICT_LEARNING_DOMAIN,
            &authority_source,
            &claim_a2
        )
        .await
        .expect("prior")
            - 0.45)
            .abs()
            < 1e-9
    );
    assert!(
        (prior(
            exec.as_ref(),
            CONFLICT_LEARNING_DOMAIN,
            &authority_source,
            &claim_b2
        )
        .await
        .expect("prior")
            - 0.55)
            .abs()
            < 1e-9
    );
    // The first pair is untouched by the second (different conclusions).
    assert!(
        (prior(
            exec.as_ref(),
            CONFLICT_LEARNING_DOMAIN,
            &authority_source,
            &claim_a
        )
        .await
        .expect("prior")
            - 0.45)
            .abs()
            < 1e-9
    );
    // No rule row was created by the learning hook: the only new rule row is
    // the C4 resolution memory (details.conflict_task), not a learning record.
    let new_rules = query(
        &exec,
        &format!(
            "SELECT id, details FROM memory WHERE kind = 'rule' AND project = {repo_b} \
             AND details.conflict_task = '{task1}';"
        ),
    )
    .await;
    assert_eq!(new_rules.len(), 1);
    assert_eq!(
        rows::scalar_string(rows::field(
            &match rows::field(&new_rules[0], "details") {
                Value::Object(details) => details.clone(),
                _ => panic!("resolution details"),
            },
            "conflict_loser"
        )),
        claim_a
    );
    // The second conflict's proposed claim is retired by supersession; its
    // decision/conclusion fields are unchanged.
    let second_proposed_after = query(&exec, &format!("SELECT * FROM {claim_a2};")).await;
    assert_eq!(text(&second_proposed_after[0], "status"), "superseded");
    for field in ["kind", "title", "content", "details", "project"] {
        assert_eq!(
            rows::field(&second_proposed_after[0], field).to_sql(),
            rows::field(&second_proposed_before[0], field).to_sql(),
            "the second proposed claim's `{field}` is unchanged"
        );
    }

    // 5. Undo: a reversal record is appended, the original event stays, the
    //    fold returns to the baseline, and a second undo is a replay.
    let undo = undo_conflict_resolution(
        &exec,
        &store,
        &task1,
        "revert the first override",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("undo");
    assert!(!undo.replayed);
    let records = read_learning_records(exec.as_ref(), CONFLICT_LEARNING_DOMAIN)
        .await
        .expect("records");
    assert_eq!(records.len(), 3, "the undo appends a reversal record");
    let reversal = records[2].reversal.as_ref().expect("reversal");
    assert_eq!(reversal.of, task1);
    assert_eq!(reversal.reason, "revert the first override");
    assert!(records[2]
        .prior_delta
        .iter()
        .all(|delta| delta.delta.abs() == PRIOR_DELTA));
    assert_eq!(records[0], *record, "the original event is preserved");
    let reversal_id = reversal_memory_id(&task1).expect("reversal id");
    let reversal_row = query(&exec, &format!("SELECT * FROM {reversal_id};")).await;
    assert_eq!(text(&reversal_row[0], "kind"), "decision");
    assert!(
        (prior(
            exec.as_ref(),
            CONFLICT_LEARNING_DOMAIN,
            &authority_source,
            &claim_a
        )
        .await
        .expect("prior")
            - 0.5)
            .abs()
            < 1e-9
    );
    assert!(
        (prior(
            exec.as_ref(),
            CONFLICT_LEARNING_DOMAIN,
            &authority_source,
            &claim_b
        )
        .await
        .expect("prior")
            - 0.5)
            .abs()
            < 1e-9
    );
    // The second event is untouched by the first undo.
    assert!(
        (prior(
            exec.as_ref(),
            CONFLICT_LEARNING_DOMAIN,
            &authority_source,
            &claim_b2
        )
        .await
        .expect("prior")
            - 0.55)
            .abs()
            < 1e-9
    );
    let replay = undo_conflict_resolution(
        &exec,
        &store,
        &task1,
        "revert the first override",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("undo replay");
    assert!(replay.replayed);
    let reversals = query(
        &exec,
        &format!("SELECT id FROM memory WHERE details.learning_reversal.of = '{task1}';"),
    )
    .await;
    assert_eq!(
        reversals.len(),
        1,
        "a second undo never appends a second reversal"
    );

    cleanup(&exec, &db_name).await;
}

fn auto_config(folder: &str, url: &str) -> Config {
    let mut cfg = Config {
        projects: vec![ProjectConfig {
            name: "Ibis".to_string(),
            working_repo_path: folder.to_string(),
            url: url.to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    cfg.identity.continuation.resolve = "auto".to_string();
    cfg
}

fn fake_judge(candidate: &str) -> ContinuationJudge {
    ContinuationJudge::decided_with(
        Judgement {
            conclusion: ContinuationConclusion::Continued {
                candidate: candidate.to_string(),
            },
            confidence: Confidence::Probable,
            rationale: "fake-judge: the trees are identical; the sighting continues the repo"
                .to_string(),
            reversible_by: ReversibleBy::action(
                "ibis identity undo --decision <task-id> --reason <text>",
            ),
        },
        ContinuationJudgeRecord {
            provider: "fake-judge".to_string(),
            model: Some("fake-model".to_string()),
            prompt_tokens: 0,
            completion_tokens: 0,
            usd_per_mtok_in: None,
            usd_per_mtok_out: None,
            cost_usd: 0.0,
        },
    )
}

#[tokio::test]
async fn c5_auto_resolution_records_learning_and_undo_reverses_it() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let repo = create_repo(&exec, "ibis").await;
    exec.execute(&format!(
        "UPDATE {repo} SET remote = 'gitlab.com/acme/ibis';"
    ))
    .await
    .expect("repo remote");
    exec.execute(&format!(
        "CREATE repo_remote SET repo = {repo}, remote = 'gitlab.com/acme/ibis', \
         first_seen = time::now(), last_seen = time::now(), active = true;"
    ))
    .await
    .expect("repo history");
    let repo_dir = tempfile::tempdir().expect("tempdir");
    let folder = repo_dir.path().to_string_lossy().to_string();
    let cfg = auto_config(&folder, "https://github.com/acme/ibis.git");
    let runner = TaskRunner::new(
        Arc::new(DbTaskStore::new(exec.clone())),
        TaskPolicy::default(),
        tokio_util::sync::CancellationToken::new(),
    );
    let store = DbTaskStore::new(exec.clone());
    let judge = fake_judge(&repo);

    let (resolved, _, pending) = resolve_repo_identities_with_continuation_and_judge(
        exec.as_ref(),
        &cfg,
        &[],
        Some(&runner),
        &NoProbe,
        Some(Arc::new(FixedEmbedding)),
        Some(&judge),
    )
    .await;
    assert!(pending.is_empty());
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].repo_id, repo,
        "the auto continuation reuses the id"
    );
    assert_eq!(resolved[0].source, RepoIdSource::Judged);

    // The recorded decision task: completed, with the auto resolution and the
    // labelled judge record.
    let task_rows = query(
        &exec,
        &format!(
            "SELECT id FROM task WHERE kind = 'memory_reflect' AND project = '{repo}' \
             AND params.decision_policy = 'auto';"
        ),
    )
    .await;
    assert_eq!(task_rows.len(), 1);
    let task_id = format!(
        "task:{}",
        rows::record_id(rows::field(&task_rows[0], "id"))
            .trim_start_matches("task:")
            .trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}')
    );
    let (_, evidence_after) = task_evidence(&store, &task_id).await;
    assert_eq!(evidence_after["resolution"]["outcome"], "continued");
    assert_eq!(evidence_after["judge"]["provider"], "fake-judge");

    // The C5 learning event: ambiguous -> continued, with the judge source.
    let records = read_learning_records(exec.as_ref(), IDENTITY_LEARNING_DOMAIN)
        .await
        .expect("records");
    assert_eq!(records.len(), 1);
    let event = records[0].event.as_ref().expect("event");
    assert_eq!(event.decision_id, task_id);
    assert_eq!(event.domain, IDENTITY_LEARNING_DOMAIN);
    assert_eq!(event.original_conclusion, "ambiguous");
    assert_eq!(event.resolved_conclusion, "continued");
    assert!(event.sources.contains(&"judge:fake-judge".to_string()));
    assert!(
        event
            .sources
            .iter()
            .any(|source| source == "sighting" || source == "config" || source == "store"),
        "{:?}",
        event.sources
    );
    assert_eq!(event.evidence_digest, evidence_digest(&evidence_after));
    let brief = without_resolution(&evidence_after);
    assert_eq!(brief["policy"], "auto");
    assert_eq!(brief["tension"], "tense");
    assert_eq!(brief["judge"]["provider"], "fake-judge");
    assert!(brief["candidate"].is_string());
    assert!(brief["evidence"].is_array());
    assert!(
        evidence_after.get("resolution").is_some(),
        "the resolution is the only appended key"
    );
    let judge_prior = prior(
        exec.as_ref(),
        IDENTITY_LEARNING_DOMAIN,
        "judge:fake-judge",
        "continued",
    )
    .await
    .expect("prior");
    let ambiguous_prior = prior(
        exec.as_ref(),
        IDENTITY_LEARNING_DOMAIN,
        "judge:fake-judge",
        "ambiguous",
    )
    .await
    .expect("prior");
    assert!((judge_prior - 0.55).abs() < 1e-9, "{judge_prior}");
    assert!((ambiguous_prior - 0.45).abs() < 1e-9, "{ambiguous_prior}");

    // The undo appends the inverse record; the original event stays.
    let event_memory = learning_memory_id(&task_id).expect("event id");
    let event_row_before = query(&exec, &format!("SELECT * FROM {event_memory};")).await;
    let undo = undo_identity_decision(
        exec.as_ref(),
        &store,
        &task_id,
        "the judge was wrong",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("undo");
    assert!(!undo.replayed);
    let records = read_learning_records(exec.as_ref(), IDENTITY_LEARNING_DOMAIN)
        .await
        .expect("records");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].event.as_ref().expect("event"), event);
    assert_eq!(records[1].reversal.as_ref().expect("reversal").of, task_id);
    let event_row_after = query(&exec, &format!("SELECT * FROM {event_memory};")).await;
    assert_eq!(
        row_sql(&event_row_after[0]),
        row_sql(&event_row_before[0]),
        "the original learning event is byte-identical after the undo"
    );
    assert!(
        (prior(
            exec.as_ref(),
            IDENTITY_LEARNING_DOMAIN,
            "judge:fake-judge",
            "continued"
        )
        .await
        .expect("prior")
            - 0.5)
            .abs()
            < 1e-9
    );
    assert!(
        (prior(
            exec.as_ref(),
            IDENTITY_LEARNING_DOMAIN,
            "judge:fake-judge",
            "ambiguous"
        )
        .await
        .expect("prior")
            - 0.5)
            .abs()
            < 1e-9
    );
    let replay = undo_identity_decision(
        exec.as_ref(),
        &store,
        &task_id,
        "the judge was wrong",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("undo replay");
    assert!(replay.replayed);
    let reversals = query(
        &exec,
        &format!("SELECT id FROM memory WHERE details.learning_reversal.of = '{task_id}';"),
    )
    .await;
    assert_eq!(reversals.len(), 1);

    cleanup(&exec, &db_name).await;
}
