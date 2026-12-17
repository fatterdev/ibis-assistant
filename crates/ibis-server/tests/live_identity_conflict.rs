//! WQ-13 C4 live acceptance: cross-scope conflict detection and propagation.
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server fails instead of skipping.
//!
//! Covered (C0 §7.3/§9.3, D3/D3a):
//! - one conflict per scope with every claim, one authority → proposed
//!   winner, two authorities → no proposed winner, zero authorities → no task;
//! - a memory shared by an explicit `member_of` edge is reachable;
//! - detection never writes a memory/tier/edge;
//! - the task envelope (`cluster_id = None`, conflict subject/policy/evidence,
//!   per-conflict active key) is idempotent;
//! - a `claim-id` resolution writes `supersedes`/`derived_from`, retires the
//!   loser through the existing supersession path and flags F1 dependents;
//! - `keep-both` and `defer` are recorded non-resolutions;
//! - the undo is an appended reversal that supersedes the resolution memory;
//! - replay is idempotent, a different outcome and a running task error.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError};
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::value::{Object, ToSql, Value};
use ibis_optimization::tasks::TaskPolicy;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::scope::{
    add_membership, create_scope, detect_scope_conflicts, ensure_home_scope, ConflictReport,
    MemberRole, ScopeConflict,
};
use ibis_search::rows;
use ibis_search::search::SearchService;
use ibis_search::ActorContext;
use ibis_server::conflict::{
    conflict_kept_both, resolve_conflict_task, undo_conflict_resolution, ConflictOutcome,
};
use ibis_server::tasks::{CreateOutcome, DbTaskStore, NewTask, TaskStore};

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
    let db_name = format!("identity_conflict_live_{}", uuid::Uuid::new_v4().simple());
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

fn detail(row: &Object, key: &str) -> String {
    let Value::Object(details) = rows::field(row, "details") else {
        return String::new();
    };
    rows::scalar_string(rows::field(details, key))
}

fn canonical(table: &str, value: &str) -> String {
    ibis_db::ids::format_record_id(table, value)
}

async fn create_repo(exec: &Arc<dyn Executor>, label: &str) -> String {
    let id = ibis_db::ids::new_repo_id();
    let mut vars = Vars::new();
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

async fn create_source_file(
    exec: &Arc<dyn Executor>,
    repo: &str,
    path: &str,
    anchor: &str,
) -> String {
    exec.execute(&format!(
        "CREATE source_file:[{repo}, '{path}'] SET path = '{path}', rel_path = '{path}', \
         hash = 'hash-{path}', anchor_hash = '{anchor}', is_head = true;"
    ))
    .await
    .expect("source file");
    format!("source_file:[{repo}, '{path}']")
}

async fn add_claim(
    service: &SearchService,
    repo: &str,
    kind: &str,
    title: &str,
    content: &str,
    derived_from: Vec<String>,
) -> String {
    let details = match kind {
        "decision" => serde_json::json!({"scope": "live-conflict"}),
        "constraint" => serde_json::json!({"applies_to": "live-conflict"}),
        _ => serde_json::json!({"enforcement": "live-conflict"}),
    };
    let mut params = AddMemoryParams {
        project_name: repo.to_string(),
        kind: kind.to_string(),
        title: title.to_string(),
        content: content.to_string(),
        details: Some(details),
        derived_from,
        ..Default::default()
    };
    service
        .add_memory(&ActorContext::LOCAL, &mut params)
        .await
        .expect("add claim")
}

struct Seed {
    exec: Arc<dyn Executor>,
    db_name: String,
    repo_a: String,
    repo_c: String,
    repo_e: String,
    team_single: String,
    team_multi: String,
    team_zero: String,
    team_shared: String,
    team_decision: String,
    claim_a_single: String,
    claim_b_single: String,
    claim_a_multi: String,
    claim_b_multi: String,
    claim_c_multi: String,
    claim_a_shared: String,
    claim_e_shared: String,
    claim_a_decision: String,
    dep_derived: String,
    dep_anchor: String,
}

async fn seed() -> Option<Seed> {
    let (exec, db_name) = connect_scratch().await?;
    let service = SearchService::new(Some(exec.clone()), Some(Arc::new(FixedEmbedding)));
    let repo_a = create_repo(&exec, "repo-a").await;
    let repo_b = create_repo(&exec, "repo-b").await;
    let repo_c = create_repo(&exec, "repo-c").await;
    let repo_d = create_repo(&exec, "repo-d").await;
    let repo_e = create_repo(&exec, "repo-e").await;

    let team_single = create_scope(exec.as_ref(), "team:single", "domain")
        .await
        .expect("team single")
        .id;
    add_membership(exec.as_ref(), &repo_a, &team_single, MemberRole::Authority)
        .await
        .expect("A authority in single");
    add_membership(exec.as_ref(), &repo_b, &team_single, MemberRole::Member)
        .await
        .expect("B member in single");

    let team_multi = create_scope(exec.as_ref(), "team:multi", "domain")
        .await
        .expect("team multi")
        .id;
    add_membership(exec.as_ref(), &repo_a, &team_multi, MemberRole::Authority)
        .await
        .expect("A authority in multi");
    add_membership(exec.as_ref(), &repo_b, &team_multi, MemberRole::Member)
        .await
        .expect("B member in multi");
    add_membership(exec.as_ref(), &repo_c, &team_multi, MemberRole::Authority)
        .await
        .expect("C authority in multi");

    let team_zero = create_scope(exec.as_ref(), "team:zero", "domain")
        .await
        .expect("team zero")
        .id;
    add_membership(exec.as_ref(), &repo_b, &team_zero, MemberRole::Member)
        .await
        .expect("B member in zero");
    add_membership(exec.as_ref(), &repo_d, &team_zero, MemberRole::Member)
        .await
        .expect("D member in zero");

    let team_shared = create_scope(exec.as_ref(), "team:shared", "domain")
        .await
        .expect("team shared")
        .id;
    add_membership(exec.as_ref(), &repo_a, &team_shared, MemberRole::Authority)
        .await
        .expect("A authority in shared");

    let team_decision = create_scope(exec.as_ref(), "team:decision", "domain")
        .await
        .expect("team decision")
        .id;
    add_membership(
        exec.as_ref(),
        &repo_a,
        &team_decision,
        MemberRole::Authority,
    )
    .await
    .expect("A authority in decision");
    add_membership(exec.as_ref(), &repo_b, &team_decision, MemberRole::Member)
        .await
        .expect("B member in decision");

    let source_b = create_source_file(&exec, &repo_b, "src/rule.rs", "anchor-conflict").await;
    let claim_b_single = add_claim(
        &service,
        &repo_b,
        "rule",
        "  use   POSTGRES ",
        "Use Postgres for the primary store.",
        vec![source_b.clone()],
    )
    .await;
    let claim_a_single = add_claim(
        &service,
        &repo_a,
        "rule",
        "Use Postgres",
        "Postgres is the authority database choice.",
        Vec::new(),
    )
    .await;
    let claim_a_multi = add_claim(
        &service,
        &repo_a,
        "rule",
        "Cache with Redis",
        "Redis is the shared cache.",
        Vec::new(),
    )
    .await;
    let claim_b_multi = add_claim(
        &service,
        &repo_b,
        "rule",
        "cache  with redis",
        "Redis is the cache.",
        Vec::new(),
    )
    .await;
    let claim_c_multi = add_claim(
        &service,
        &repo_c,
        "rule",
        "CACHE WITH REDIS",
        "Redis is the only cache.",
        Vec::new(),
    )
    .await;
    add_claim(
        &service,
        &repo_b,
        "rule",
        "Log with JSON",
        "JSON logs.",
        Vec::new(),
    )
    .await;
    add_claim(
        &service,
        &repo_d,
        "rule",
        "log with json",
        "JSON logs only.",
        Vec::new(),
    )
    .await;
    let claim_a_shared = add_claim(
        &service,
        &repo_a,
        "constraint",
        "Share the schema",
        "The schema is shared.",
        Vec::new(),
    )
    .await;
    let claim_e_shared = add_claim(
        &service,
        &repo_e,
        "constraint",
        "share  the SCHEMA",
        "The schema is shared from E.",
        Vec::new(),
    )
    .await;
    add_membership(
        exec.as_ref(),
        &claim_e_shared,
        &team_shared,
        MemberRole::Member,
    )
    .await
    .expect("E memory shared into team:shared");
    let claim_a_decision = add_claim(
        &service,
        &repo_a,
        "decision",
        "Adopt trunk",
        "Trunk-based development.",
        Vec::new(),
    )
    .await;
    add_claim(
        &service,
        &repo_b,
        "decision",
        "adopt  trunk",
        "Trunk-based development for B.",
        Vec::new(),
    )
    .await;

    // F1 dependents of the losing single-authority claim: one through the
    // derived_from edge, one through the shared structural anchor.
    let dep_derived = add_claim(
        &service,
        &repo_b,
        "fact",
        "Billing reads the database rule",
        "This note depends on the B postgres rule.",
        vec![claim_b_single.clone()],
    )
    .await;
    let dep_anchor = add_claim(
        &service,
        &repo_b,
        "fact",
        "The rule source moved",
        "This note shares the source anchor with the B postgres rule.",
        vec![source_b],
    )
    .await;

    Some(Seed {
        exec,
        db_name,
        repo_a,
        repo_c,
        repo_e,
        team_single,
        team_multi,
        team_zero,
        team_shared,
        team_decision,
        claim_a_single,
        claim_b_single,
        claim_a_multi,
        claim_b_multi,
        claim_c_multi,
        claim_a_shared,
        claim_e_shared,
        claim_a_decision,
        dep_derived,
        dep_anchor,
    })
}

fn find<'a>(report: &'a ConflictReport, scope: &str, key: &str) -> &'a ScopeConflict {
    report
        .conflicts
        .iter()
        .find(|conflict| conflict.scope == scope && conflict.key == key)
        .unwrap_or_else(|| {
            panic!(
                "no conflict {scope} {key}; got {:?}",
                report
                    .conflicts
                    .iter()
                    .map(|conflict| (&conflict.scope, &conflict.key))
                    .collect::<Vec<_>>()
            )
        })
}

fn claim<'a>(
    conflict: &'a ScopeConflict,
    memory_id: &str,
) -> &'a ibis_search::memory::scope::ConflictClaim {
    conflict
        .claims
        .iter()
        .find(|claim| claim.memory_id == memory_id)
        .unwrap_or_else(|| panic!("claim {memory_id} not in conflict {}", conflict.subject()))
}

async fn enqueue(
    store: &DbTaskStore,
    conflict: &ScopeConflict,
) -> (String, ibis_server::tasks::TaskRow) {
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
            let id = ibis_db::ids::record_id_to_plain(&row.id);
            (id, row)
        }
    }
}

async fn snapshot(exec: &Arc<dyn Executor>) -> (Vec<String>, Vec<String>, Vec<String>) {
    let memories = query(
        exec,
        "SELECT id, status, structural_state, memory_tier, pinned, updated_at \
         FROM memory ORDER BY id;",
    )
    .await;
    let memberships = query(
        exec,
        "SELECT id, in, out, role, status FROM member_of ORDER BY id;",
    )
    .await;
    let mut edges = query(exec, "SELECT id, in, out FROM supersedes ORDER BY id;").await;
    edges.extend(query(exec, "SELECT id, in, out FROM derived_from ORDER BY id;").await);
    let render = |rows: Vec<Object>| {
        rows.iter()
            .map(|row| Value::Object(row.clone()).to_sql())
            .collect()
    };
    (render(memories), render(memberships), render(edges))
}

#[tokio::test]
async fn conflict_detection_lists_claims_and_never_writes() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some(seed) = seed().await else {
        return;
    };

    let before = snapshot(&seed.exec).await;
    let report = detect_scope_conflicts(seed.exec.as_ref())
        .await
        .expect("detect conflicts");
    let after = snapshot(&seed.exec).await;
    assert_eq!(before, after, "detection never writes a memory/tier/edge");
    assert!(report.claims_scanned >= 10, "{report:?}");

    // D3: one claimant authority proposes its claim.
    let single = find(&report, &seed.team_single, "use postgres");
    assert_eq!(single.claims.len(), 2, "every claim is listed");
    assert_eq!(
        single.proposed_winner.as_deref(),
        Some(seed.claim_a_single.as_str())
    );
    assert!(single.authorities.contains(&seed.repo_a));
    assert_eq!(claim(single, &seed.claim_a_single).role, "authority");
    assert_eq!(claim(single, &seed.claim_b_single).role, "member");
    assert_eq!(claim(single, &seed.claim_b_single).via, "repo");
    assert!(claim(single, &seed.claim_b_single)
        .content_digest
        .starts_with("sha256:"));
    assert!(!claim(single, &seed.claim_b_single).derived_from.is_empty());

    // D3a: two claimant authorities have no default winner, and both are
    // listed.
    let multi = find(&report, &seed.team_multi, "cache with redis");
    assert_eq!(multi.claims.len(), 3);
    assert_eq!(multi.proposed_winner, None);
    assert!(multi.authorities.contains(&seed.repo_a));
    assert!(multi.authorities.contains(&seed.repo_c));
    assert_eq!(claim(multi, &seed.claim_c_multi).role, "authority");
    assert!(multi.reason().contains("no default winner"));

    // Zero authorities: no task (not in the report).
    assert!(
        !report
            .conflicts
            .iter()
            .any(|conflict| conflict.scope == seed.team_zero),
        "a scope with no authority is not a conflict"
    );

    // An explicit memory member_of edge makes a claim reachable in a scope
    // where its owner repo is not a member.
    let shared = find(&report, &seed.team_shared, "share the schema");
    assert_eq!(
        shared.proposed_winner.as_deref(),
        Some(seed.claim_a_shared.as_str())
    );
    assert_eq!(claim(shared, &seed.claim_e_shared).via, "memory");
    assert_eq!(claim(shared, &seed.claim_e_shared).role, "");
    assert_eq!(claim(shared, &seed.claim_e_shared).owner_repo, seed.repo_e);

    // The decision kind is a claim too.
    let decision = find(&report, &seed.team_decision, "adopt trunk");
    assert_eq!(
        decision.proposed_winner.as_deref(),
        Some(seed.claim_a_decision.as_str())
    );
    assert_eq!(decision.kind, "decision");

    // The task envelope: cluster_id = None, conflict subject/policy, scope
    // project, per-conflict active key; a second enqueue joins the row.
    let store = DbTaskStore::new(seed.exec.clone());
    let (task_id, row) = enqueue(&store, single).await;
    assert_eq!(row.kind, "memory_reflect");
    assert_eq!(row.status, "queued");
    assert_eq!(row.project.as_deref(), Some(single.scope.as_str()));
    let expected_key =
        format!("memory_reflect:conflict:{}:{}", single.scope, single.key).to_lowercase();
    assert_eq!(row.active_key.as_deref(), Some(expected_key.as_str()));
    let params = row.params.as_ref().expect("params");
    assert!(params.cluster_id.is_none(), "the cluster pass must skip it");
    assert_eq!(
        params.decision_subject.as_deref(),
        Some(format!("conflict:{}:{}", single.scope, single.key).as_str())
    );
    assert_eq!(params.decision_policy.as_deref(), Some("task"));
    let evidence: serde_json::Value =
        serde_json::from_str(params.decision_evidence.as_deref().expect("evidence"))
            .expect("evidence JSON");
    assert_eq!(evidence["scope"], single.scope);
    assert_eq!(evidence["key"], single.key);
    assert_eq!(evidence["kind"], "rule");
    assert_eq!(evidence["claims"].as_array().expect("claims").len(), 2);
    assert_eq!(evidence["proposed_winner"], seed.claim_a_single);
    assert_eq!(evidence["detector_version"], "wq13-c4.1");
    assert!(evidence["detected_at"].is_string());

    let (again, again_row) = enqueue(&store, single).await;
    assert_eq!(again, task_id, "the active key is idempotent");
    assert_eq!(again_row.status, "queued");
    assert!(!conflict_kept_both(seed.exec.as_ref(), &single.subject())
        .await
        .expect("keep-both lookup"));

    cleanup(&seed.exec, &seed.db_name).await;
}

#[tokio::test]
async fn claim_resolution_records_edges_and_propagates() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some(seed) = seed().await else {
        return;
    };
    let report = detect_scope_conflicts(seed.exec.as_ref())
        .await
        .expect("detect");
    let single = find(&report, &seed.team_single, "use postgres");
    let store = DbTaskStore::new(seed.exec.clone());
    let (task_id, _) = enqueue(&store, single).await;

    let resolution = resolve_conflict_task(
        &seed.exec,
        &store,
        &task_id,
        ConflictOutcome::Claim(seed.claim_a_single.clone()),
        "the authority claim wins",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("resolve");
    assert_eq!(resolution.outcome, seed.claim_a_single);
    assert!(!resolution.replayed);
    assert_eq!(resolution.memories.len(), 1);
    assert!(resolution.flagged.contains(&seed.dep_derived));
    assert!(resolution.flagged.contains(&seed.dep_anchor));
    assert!(!resolution.reflections.is_empty());

    // The losing claim is retired through the existing supersession path; its
    // row and edges are preserved.
    let loser = query(
        &seed.exec,
        &format!("SELECT status FROM {};", seed.claim_b_single),
    )
    .await;
    assert_eq!(text(&loser[0], "status"), "superseded");
    let winner = query(
        &seed.exec,
        &format!("SELECT status FROM {};", seed.claim_a_single),
    )
    .await;
    assert_eq!(text(&winner[0], "status"), "current");

    let resolution_id = resolution.memories[0].clone();
    let resolution_row = query(&seed.exec, &format!("SELECT * FROM {resolution_id};")).await;
    assert_eq!(text(&resolution_row[0], "kind"), "rule");
    assert_eq!(
        canonical("repo", &text(&resolution_row[0], "project")),
        seed.repo_a,
        "the resolution memory lives in the winner's repo"
    );
    assert_eq!(detail(&resolution_row[0], "scope"), seed.team_single);
    assert_eq!(detail(&resolution_row[0], "conflict_task"), task_id);
    assert_eq!(
        detail(&resolution_row[0], "conflict_loser"),
        seed.claim_b_single
    );
    assert!(text(&resolution_row[0], "content").contains("authority claim wins"));
    let supersedes = query(
        &seed.exec,
        &format!("SELECT out FROM supersedes WHERE in = {resolution_id};"),
    )
    .await;
    assert_eq!(
        canonical(
            "memory",
            &rows::record_id(rows::field(&supersedes[0], "out"))
        ),
        seed.claim_b_single
    );
    let derived = query(
        &seed.exec,
        &format!("SELECT out FROM derived_from WHERE in = {resolution_id};"),
    )
    .await;
    assert_eq!(
        canonical("memory", &rows::record_id(rows::field(&derived[0], "out"))),
        seed.claim_a_single
    );

    // The resolution is recorded in the task evidence.
    let row = store.get(&task_id).await.expect("get").expect("row");
    assert_eq!(row.status, "completed");
    assert!(row.active_key.is_none());
    let params = row.params.as_ref().expect("params");
    let evidence: serde_json::Value =
        serde_json::from_str(params.decision_evidence.as_deref().expect("evidence"))
            .expect("evidence JSON");
    let recorded = &evidence["resolution"];
    assert_eq!(recorded["outcome"], seed.claim_a_single);
    assert_eq!(recorded["reason"], "the authority claim wins");
    assert_eq!(recorded["actor"], "tester");
    assert_eq!(recorded["scope"], single.scope);
    assert_eq!(recorded["task"], task_id);
    assert_eq!(recorded["claims"].as_array().expect("claims").len(), 2);
    assert_eq!(recorded["winner"], seed.claim_a_single);
    assert_eq!(recorded["losers"][0], seed.claim_b_single);
    assert_eq!(recorded["memories"][0], resolution_id);
    assert!(recorded["timestamp"].is_number());
    assert!(recorded["reversible_by"]
        .as_str()
        .expect("reversible_by")
        .contains("memory conflict undo"));
    assert_eq!(
        recorded["propagation"]["flagged"]
            .as_array()
            .expect("flagged")
            .len(),
        2
    );

    // F1 propagation: both the derived_from dependent and the anchor-equal
    // dependent are structurally changed and a structural reflection is
    // queued through the existing path.
    let dep_derived = query(
        &seed.exec,
        &format!("SELECT structural_state FROM {};", seed.dep_derived),
    )
    .await;
    assert_eq!(text(&dep_derived[0], "structural_state"), "changed");
    let dep_anchor = query(
        &seed.exec,
        &format!("SELECT structural_state FROM {};", seed.dep_anchor),
    )
    .await;
    assert_eq!(text(&dep_anchor[0], "structural_state"), "changed");
    let reflections = query(
        &seed.exec,
        "SELECT id FROM task WHERE requested_by = 'conflict_resolution' \
         AND kind = 'memory_reflect';",
    )
    .await;
    assert!(
        !reflections.is_empty(),
        "the dependent reflection uses the existing structural envelope"
    );

    // Replay is idempotent; a different outcome errors; a running task errors.
    let replay = resolve_conflict_task(
        &seed.exec,
        &store,
        &task_id,
        ConflictOutcome::Claim(seed.claim_a_single.clone()),
        "the authority claim wins",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.memories, resolution.memories);
    let count = query(
        &seed.exec,
        &format!(
            "SELECT count() AS n FROM memory WHERE details.conflict_task = '{task_id}' GROUP ALL;"
        ),
    )
    .await;
    assert_eq!(rows::numeric_float(rows::field(&count[0], "n")) as usize, 1);
    let different = resolve_conflict_task(
        &seed.exec,
        &store,
        &task_id,
        ConflictOutcome::KeepBoth,
        "changed my mind",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect_err("a different outcome must error");
    assert!(different.contains("already resolved"), "{different}");

    let multi = find(&report, &seed.team_multi, "cache with redis");
    let (running_task, _) = enqueue(&store, multi).await;
    let claimed = store
        .claim(&running_task, "test-runner", &TaskPolicy::default())
        .await
        .expect("claim");
    assert!(claimed.is_some());
    let running = resolve_conflict_task(
        &seed.exec,
        &store,
        &running_task,
        ConflictOutcome::KeepBoth,
        "x",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect_err("a running task must error");
    assert!(running.contains("only a queued conflict task"), "{running}");

    // A decision conflict writes a decision resolution memory.
    let decision = find(&report, &seed.team_decision, "adopt trunk");
    let (decision_task, _) = enqueue(&store, decision).await;
    let decision_resolution = resolve_conflict_task(
        &seed.exec,
        &store,
        &decision_task,
        ConflictOutcome::Claim(seed.claim_a_decision.clone()),
        "the authority decision wins",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("resolve decision");
    let decision_memory = query(
        &seed.exec,
        &format!("SELECT * FROM {};", decision_resolution.memories[0]),
    )
    .await;
    assert_eq!(text(&decision_memory[0], "kind"), "decision");
    assert_eq!(detail(&decision_memory[0], "scope"), seed.team_decision);

    cleanup(&seed.exec, &seed.db_name).await;
}

#[tokio::test]
async fn keep_both_and_defer_are_recorded_non_resolutions() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some(seed) = seed().await else {
        return;
    };
    let report = detect_scope_conflicts(seed.exec.as_ref())
        .await
        .expect("detect");
    let store = DbTaskStore::new(seed.exec.clone());

    // keep-both: explicit non-resolution. No supersession, no propagation.
    let multi = find(&report, &seed.team_multi, "cache with redis");
    let (multi_task, _) = enqueue(&store, multi).await;
    let keep_both = resolve_conflict_task(
        &seed.exec,
        &store,
        &multi_task,
        ConflictOutcome::KeepBoth,
        "both teams keep their cache",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("keep both");
    assert_eq!(keep_both.outcome, "keep-both");
    assert_eq!(keep_both.task_status, "completed");
    assert!(keep_both.memories.is_empty());
    assert!(conflict_kept_both(seed.exec.as_ref(), &multi.subject())
        .await
        .expect("keep-both lookup"));
    for claim_id in [
        &seed.claim_a_multi,
        &seed.claim_b_multi,
        &seed.claim_c_multi,
    ] {
        let row = query(&seed.exec, &format!("SELECT status FROM {claim_id};")).await;
        assert_eq!(text(&row[0], "status"), "current", "{claim_id}");
    }
    let resolution_memories = query(
        &seed.exec,
        &format!(
            "SELECT id FROM memory WHERE details.conflict_task = '{multi_task}' AND \
             details.conflict_loser != NONE;"
        ),
    )
    .await;
    assert!(resolution_memories.is_empty());
    let reflections = query(
        &seed.exec,
        "SELECT id FROM task WHERE requested_by = 'conflict_resolution';",
    )
    .await;
    assert!(reflections.is_empty(), "keep-both never propagates");
    let row = store.get(&multi_task).await.expect("get").expect("row");
    let evidence: serde_json::Value = serde_json::from_str(
        row.params
            .as_ref()
            .and_then(|params| params.decision_evidence.as_deref())
            .expect("evidence"),
    )
    .expect("JSON");
    assert_eq!(evidence["resolution"]["outcome"], "keep-both");
    assert_eq!(
        evidence["resolution"]["reason"],
        "both teams keep their cache"
    );

    // defer: the task stays queued with the updated reason/evidence.
    let shared = find(&report, &seed.team_shared, "share the schema");
    let (shared_task, _) = enqueue(&store, shared).await;
    let deferred = resolve_conflict_task(
        &seed.exec,
        &store,
        &shared_task,
        ConflictOutcome::Defer,
        "wait for the schema review",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("defer");
    assert_eq!(deferred.outcome, "defer");
    assert_eq!(deferred.task_status, "queued");
    let row = store
        .get(&shared_task)
        .await
        .expect("get")
        .expect("queued row");
    assert_eq!(row.status, "queued");
    assert!(row
        .params
        .as_ref()
        .and_then(|params| params.decision_reason.as_deref())
        .unwrap_or_default()
        .contains("deferred: wait for the schema review"));
    let evidence: serde_json::Value = serde_json::from_str(
        row.params
            .as_ref()
            .and_then(|params| params.decision_evidence.as_deref())
            .expect("evidence"),
    )
    .expect("JSON");
    assert_eq!(evidence["resolution"]["outcome"], "defer");
    assert_eq!(evidence["resolution"]["task_status"], "queued");
    let (again, _) = enqueue(&store, shared).await;
    assert_eq!(again, shared_task, "defer keeps the active key");

    cleanup(&seed.exec, &seed.db_name).await;
}

#[tokio::test]
async fn undo_supersedes_the_resolution_without_rewriting_it() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some(seed) = seed().await else {
        return;
    };
    let report = detect_scope_conflicts(seed.exec.as_ref())
        .await
        .expect("detect");
    let single = find(&report, &seed.team_single, "use postgres");
    let store = DbTaskStore::new(seed.exec.clone());
    let (task_id, _) = enqueue(&store, single).await;
    let resolution = resolve_conflict_task(
        &seed.exec,
        &store,
        &task_id,
        ConflictOutcome::Claim(seed.claim_a_single.clone()),
        "the authority claim wins",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("resolve");
    let resolution_id = resolution.memories[0].clone();
    let resolution_before = query(&seed.exec, &format!("SELECT * FROM {resolution_id};")).await;
    let task_before = store.get(&task_id).await.expect("get").expect("row");
    let evidence_before = task_before
        .params
        .as_ref()
        .and_then(|params| params.decision_evidence.clone())
        .expect("evidence");

    let undo = undo_conflict_resolution(
        &seed.exec,
        &store,
        &task_id,
        "revert to keep-both",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("undo");
    assert!(!undo.replayed);
    assert_eq!(undo.resolution_memories, vec![resolution_id.clone()]);
    assert_eq!(undo.memories.len(), 1);
    let undo_id = undo.memories[0].clone();

    let resolution_after = query(&seed.exec, &format!("SELECT * FROM {resolution_id};")).await;
    assert_eq!(
        text(&resolution_after[0], "status"),
        "superseded",
        "the existing supersession path retires the resolution memory"
    );
    assert_eq!(
        text(&resolution_after[0], "content"),
        text(&resolution_before[0], "content"),
        "the resolution content is never rewritten"
    );
    let undo_row = query(&seed.exec, &format!("SELECT * FROM {undo_id};")).await;
    assert_eq!(text(&undo_row[0], "kind"), "rule");
    assert!(text(&undo_row[0], "title").contains("undone"));
    assert!(text(&undo_row[0], "content").contains("keep both"));
    assert_eq!(detail(&undo_row[0], "conflict_undo_of"), resolution_id);
    let supersedes = query(
        &seed.exec,
        &format!("SELECT out FROM supersedes WHERE in = {undo_id};"),
    )
    .await;
    assert_eq!(
        canonical(
            "memory",
            &rows::record_id(rows::field(&supersedes[0], "out"))
        ),
        resolution_id
    );
    let derived = query(
        &seed.exec,
        &format!("SELECT out FROM derived_from WHERE in = {undo_id};"),
    )
    .await;
    assert_eq!(
        canonical("memory", &rows::record_id(rows::field(&derived[0], "out"))),
        resolution_id
    );

    // The task row's resolution is unchanged and the losing claim stays
    // superseded; the reversal is a new fact, not a rewrite.
    let task_after = store.get(&task_id).await.expect("get").expect("row");
    assert_eq!(
        task_after
            .params
            .as_ref()
            .and_then(|params| params.decision_evidence.clone())
            .expect("evidence"),
        evidence_before
    );
    let loser = query(
        &seed.exec,
        &format!("SELECT status FROM {};", seed.claim_b_single),
    )
    .await;
    assert_eq!(text(&loser[0], "status"), "superseded");

    let replay = undo_conflict_resolution(
        &seed.exec,
        &store,
        &task_id,
        "revert to keep-both",
        "tester",
        Some(Arc::new(FixedEmbedding)),
    )
    .await
    .expect("undo replay");
    assert!(replay.replayed);
    assert_eq!(replay.memories, undo.memories);
    let count = query(
        &seed.exec,
        &format!(
            "SELECT count() AS n FROM memory WHERE details.conflict_undo_of = '{resolution_id}' \
             GROUP ALL;"
        ),
    )
    .await;
    assert_eq!(rows::numeric_float(rows::field(&count[0], "n")) as usize, 1);

    cleanup(&seed.exec, &seed.db_name).await;
}
