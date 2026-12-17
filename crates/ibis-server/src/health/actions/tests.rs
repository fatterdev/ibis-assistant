//! Unit tests for the WQ-14 T2.1 `auto_safe` executor.
//!
//! The fake executor answers the handful of SQL shapes the executor uses and
//! records every statement, so the tests can assert the whitelist, the
//! preconditions, the audit and the absence of memory mutations without a live
//! database. The live 4.0.0 suite covers the real SQL.

use super::*;

use std::collections::BTreeSet;
use std::sync::Mutex;

use async_trait::async_trait;
use ibis_core::health::{AdviceRuleState, HealthAction, HealthScope, Severity};
use ibis_db::value::Object;

const KEY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const KEY_C: &str = "cccccccccccccccccccccccccccccccc";
const KEY_D: &str = "dddddddddddddddddddddddddddddddd";
const KEY_E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

#[derive(Clone)]
struct TestAdvice {
    rule: AdviceRuleId,
    severity: Severity,
    status: AdviceStatus,
    scope: HealthScope,
    project: Option<String>,
    dedupe_key: String,
    action: HealthActionKind,
    evidence: BTreeMap<MetricName, f64>,
    expires_at: String,
    active: bool,
    confidence: f64,
    applied_at: Option<String>,
    outcome: Option<Value>,
}

impl TestAdvice {
    fn new(
        rule: AdviceRuleId,
        action: HealthActionKind,
        dedupe_key: &str,
        project: Option<&str>,
    ) -> Self {
        TestAdvice {
            rule,
            severity: Severity::Warn,
            status: AdviceStatus::Open,
            scope: project.map_or(HealthScope::Global, |_| HealthScope::Project),
            project: project.map(str::to_string),
            dedupe_key: dedupe_key.to_string(),
            action,
            evidence: BTreeMap::new(),
            expires_at: "2099-01-01T00:00:00Z".to_string(),
            active: true,
            confidence: 1.0,
            applied_at: None,
            outcome: None,
        }
    }

    fn confidence(mut self, confidence: f64) -> Self {
        self.confidence = confidence;
        self
    }
}

#[derive(Default)]
struct FakeState {
    advice: Vec<TestAdvice>,
    deleted: BTreeMap<String, u64>,
    running_tasks: f64,
    queries: Vec<String>,
    applied: Vec<(String, Value)>,
    fail_on: Option<String>,
}

#[derive(Default)]
struct FakeDb {
    state: Mutex<FakeState>,
}

fn fake(advice: Vec<TestAdvice>, deleted: &[(&str, u64)], running_tasks: f64) -> FakeDb {
    let mut state = FakeState {
        advice,
        running_tasks,
        ..FakeState::default()
    };
    for (table, rows) in deleted {
        state.deleted.insert((*table).to_string(), *rows);
    }
    FakeDb {
        state: Mutex::new(state),
    }
}

impl FakeDb {
    fn queries(&self) -> Vec<String> {
        self.state.lock().unwrap().queries.clone()
    }

    fn writes(&self) -> Vec<String> {
        self.queries()
            .into_iter()
            .filter(|sql| sql.contains("DELETE ") || sql.contains("UPDATE "))
            .collect()
    }

    fn advice_status(&self, dedupe_key: &str) -> Option<AdviceStatus> {
        self.state
            .lock()
            .unwrap()
            .advice
            .iter()
            .find(|advice| advice.dedupe_key == dedupe_key)
            .map(|advice| advice.status)
    }

    fn applied(&self) -> Vec<(String, Value)> {
        self.state.lock().unwrap().applied.clone()
    }

    fn with_failure(self, needle: &str) -> Self {
        self.state.lock().unwrap().fail_on = Some(needle.to_string());
        self
    }
}

fn advice_value(advice: &TestAdvice) -> Value {
    let mut row = Object::new();
    row.insert("rule", Value::from_t(advice.rule.as_str()));
    row.insert("severity", Value::from_t(advice.severity.as_str()));
    row.insert("status", Value::from_t(advice.status.as_str()));
    row.insert("scope", Value::from_t(advice.scope.as_str()));
    row.insert(
        "project",
        advice
            .project
            .as_deref()
            .map(Value::from_t)
            .unwrap_or(Value::None),
    );
    row.insert("dedupe_key", Value::from_t(advice.dedupe_key.as_str()));
    let mut evidence = Object::new();
    for (metric, value) in &advice.evidence {
        evidence.insert(metric.as_str(), Value::from_t(*value));
    }
    row.insert("evidence", Value::Object(evidence));
    row.insert("message", Value::from_t("test advice"));
    let mut action = Object::new();
    action.insert("kind", Value::from_t(advice.action.as_str()));
    let mut args = Object::new();
    args.insert("dry_run", Value::from_t("false"));
    action.insert("args", Value::Object(args));
    row.insert("action", Value::Object(action));
    row.insert("outcome", advice.outcome.clone().unwrap_or(Value::None));
    row.insert("created_at", Value::from_t("2026-12-01T10:00:00Z"));
    row.insert("updated_at", Value::from_t("2026-12-01T10:00:00Z"));
    row.insert(
        "applied_at",
        advice
            .applied_at
            .as_deref()
            .map(Value::from_t)
            .unwrap_or(Value::None),
    );
    row.insert("expires_at", Value::from_t(advice.expires_at.as_str()));
    Value::Object(row)
}

fn health_state_value(state: &FakeState) -> Value {
    let mut rules = Object::new();
    for advice in &state.advice {
        let key = advice::state_key(advice.rule, advice.scope, advice.project.as_deref());
        let mut row = Object::new();
        row.insert("active", Value::from_t(advice.active));
        row.insert("consecutive", Value::from_t(1i64));
        row.insert("clear_consecutive", Value::from_t(0i64));
        row.insert("last_value", Value::None);
        row.insert("last_fired_at", Value::None);
        row.insert("cooldown_until", Value::None);
        row.insert("window_start", Value::None);
        row.insert("confidence", Value::from_t(advice.confidence));
        rules.insert(key, Value::Object(row));
    }
    let mut health_state = Object::new();
    health_state.insert("dry_run", Value::from_t(false));
    health_state.insert("rules", Value::Object(rules));
    let mut row = Object::new();
    row.insert("health_state", Value::Object(health_state));
    Value::from_t(vec![Value::Object(row)])
}

fn count_outcome(value: f64) -> QueryOutcome {
    let mut row = Object::new();
    row.insert("value", Value::from_t(value));
    QueryOutcome::Single(Value::from_t(vec![Value::Object(row)]))
}

fn array_of_rows(rows: u64) -> Value {
    Value::from_t(
        (0..rows)
            .map(|index| {
                let mut row = Object::new();
                row.insert("id", Value::from_t(index as i64));
                Value::Object(row)
            })
            .collect::<Vec<_>>(),
    )
}

fn delete_target(statement: &str) -> Option<&str> {
    let mut parts = statement.split_whitespace();
    if parts.next()? != "DELETE" {
        return None;
    }
    let first = parts.next()?;
    if first == "FROM" {
        parts.next()
    } else {
        Some(first)
    }
}

fn mutation_outcome(sql: &str, state: &FakeState) -> QueryOutcome {
    let mut statements = Vec::new();
    for statement in sql.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        match delete_target(statement) {
            Some(table) => statements.push(array_of_rows(
                state.deleted.get(table).copied().unwrap_or(0),
            )),
            None => statements.push(Value::None),
        }
    }
    if statements.len() == 1 {
        QueryOutcome::Single(statements.remove(0))
    } else {
        QueryOutcome::Multi(statements)
    }
}

fn count_table(sql: &str) -> &'static str {
    for table in [
        "embedding_cache",
        "llm_response_cache",
        "memory_access",
        "metric_sample",
        "health_snapshot",
        "task",
    ] {
        if sql.contains(&format!("FROM {table}")) {
            return table;
        }
    }
    ""
}

#[async_trait]
impl Executor for FakeDb {
    async fn execute(&self, sql: &str) -> Result<QueryOutcome, ibis_db::DbError> {
        self.smart_query(sql, Vars::new()).await
    }

    async fn smart_query(&self, sql: &str, vars: Vars) -> Result<QueryOutcome, ibis_db::DbError> {
        let mut state = self.state.lock().unwrap();
        state.queries.push(sql.to_string());
        if let Some(needle) = &state.fail_on {
            if sql.contains(needle.as_str()) {
                return Err(ibis_db::DbError::Query {
                    message: format!("fake failure on {needle}"),
                    duration_ms: 0,
                });
            }
        }

        if sql.contains("FROM health_advice WHERE updated_at") {
            let rows = state.advice.iter().map(advice_value).collect::<Vec<_>>();
            return Ok(QueryOutcome::Single(Value::from_t(rows)));
        }
        if sql.contains("SELECT health_state FROM system:health") {
            return Ok(QueryOutcome::Single(health_state_value(&state)));
        }
        if sql.contains("rule = 'stale_index' AND status = 'applied'") {
            let applied = state
                .advice
                .iter()
                .filter(|advice| {
                    advice.rule == AdviceRuleId::StaleIndex
                        && advice.status == AdviceStatus::Applied
                })
                .count();
            return Ok(count_outcome(applied as f64));
        }
        if sql.contains("lease_expires_at < time::now()") && sql.contains("count()") {
            let tasks = state.deleted.get("task").copied().unwrap_or(0);
            return Ok(count_outcome(tasks as f64));
        }
        if sql.contains("FROM task WHERE status = 'running'") && sql.contains("count()") {
            return Ok(count_outcome(state.running_tasks));
        }
        if sql.contains("SELECT count()") {
            let table = count_table(sql);
            let rows = state.deleted.get(table).copied().unwrap_or(0);
            return Ok(count_outcome(rows as f64));
        }
        if sql.contains("UPDATE health_advice SET status = 'applied'") {
            let key = vars
                .get("key")
                .and_then(|value| match value {
                    Value::String(key) => Some(key.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let outcome = vars.get("outcome").cloned().unwrap_or(Value::None);
            let mut found = false;
            if let Some(advice) = state.advice.iter_mut().find(|advice| {
                advice.dedupe_key == key
                    && matches!(
                        advice.status,
                        AdviceStatus::Open | AdviceStatus::Acknowledged
                    )
            }) {
                advice.status = AdviceStatus::Applied;
                advice.applied_at = Some("2026-12-01T10:01:00Z".to_string());
                advice.outcome = Some(outcome.clone());
                found = true;
            }
            if !found {
                return Ok(QueryOutcome::Single(Value::None));
            }
            state.applied.push((key.clone(), outcome));
            let mut row = Object::new();
            row.insert("dedupe_key", Value::from_t(key));
            return Ok(QueryOutcome::Single(Value::from_t(vec![Value::Object(
                row,
            )])));
        }
        if sql.contains("UPDATE task SET status = 'queued'") {
            let tasks = state.deleted.get("task").copied().unwrap_or(0);
            return Ok(QueryOutcome::Single(array_of_rows(tasks)));
        }
        if sql.contains("DELETE ") || sql.contains("BEGIN TRANSACTION") {
            return Ok(mutation_outcome(sql, &state));
        }
        Ok(QueryOutcome::Single(Value::None))
    }
}

fn health_advice(
    rule: AdviceRuleId,
    project: Option<&str>,
    action: HealthActionKind,
    expires_at: Option<&str>,
) -> HealthAdvice {
    let mut advice = HealthAdvice::new(
        rule,
        Severity::Warn,
        project.map_or(HealthScope::Global, |_| HealthScope::Project),
        project.map(str::to_string),
        KEY_A,
        "test",
    );
    advice.action = Some(HealthAction::new(action));
    advice.expires_at = expires_at.map(str::to_string);
    advice
}

fn rule_state(advice: &HealthAdvice, active: bool, confidence: f64) -> HealthAdviceState {
    let mut state = HealthAdviceState::default();
    state.rules.insert(
        advice::state_key(advice.rule, advice.scope, advice.project.as_deref()),
        AdviceRuleState {
            active,
            confidence,
            ..AdviceRuleState::default()
        },
    );
    state
}

fn rule(id: AdviceRuleId) -> &'static AdviceRule {
    rules::RULES
        .iter()
        .find(|rule| rule.id == id)
        .expect("shipped rule")
}

fn resolved(cfg: &Config, id: AdviceRuleId) -> ResolvedRule {
    rules::resolve(&cfg.health.advice)
        .into_iter()
        .find(|resolved| resolved.rule.id == id)
        .expect("resolved rule")
}

fn ready_inputs() -> DecisionInputs {
    DecisionInputs {
        enabled: true,
        mode: HealthAdviceMode::AutoSafe,
        heavy_running: false,
        ingest_available: true,
        ingest_allowed: true,
        ingest_daily_cap: 3,
        ingest_applied_24h: 0,
        ingest_started_this_tick: false,
    }
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
        .expect("timestamp")
        .with_timezone(&Utc)
}

#[derive(Default)]
struct RecordingSink {
    calls: Mutex<Vec<String>>,
}

impl RecordingSink {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl IngestSink for RecordingSink {
    fn enqueue(&self, project: &str) -> Result<(), ActionReason> {
        self.calls.lock().unwrap().push(project.to_string());
        Ok(())
    }
}

fn write_targets(sql: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for statement in sql.split(';') {
        let tokens = statement.split_whitespace().collect::<Vec<_>>();
        if tokens.is_empty() {
            continue;
        }
        match tokens[0] {
            "DELETE" => {
                let target = if tokens.get(1).copied() == Some("FROM") {
                    tokens.get(2)
                } else {
                    tokens.get(1)
                };
                if let Some(target) = target {
                    targets.push((*target).to_string());
                }
            }
            "UPDATE" | "UPSERT" | "CREATE" => {
                if let Some(target) = tokens.get(1) {
                    targets.push((*target).to_string());
                }
            }
            _ => {}
        }
    }
    targets
}

#[test]
fn whitelist_covers_the_five_actions_and_excludes_manual() {
    for kind in [
        HealthActionKind::PruneExpiredCaches,
        HealthActionKind::PruneAccessLog,
        HealthActionKind::PruneHealthSamples,
        HealthActionKind::RequeueExpiredTasks,
        HealthActionKind::IncrementalIngest,
    ] {
        assert!(kind.is_auto_safe(), "{kind:?} must be auto-safe");
    }
    assert!(!HealthActionKind::Manual.is_auto_safe());
    for shipped in rules::RULES {
        if shipped.auto_safe {
            assert!(shipped.action.kind.is_auto_safe(), "{}", shipped.id);
            assert!(
                action_allowed(shipped.id, shipped.action.kind),
                "{}",
                shipped.id
            );
        } else {
            assert_eq!(shipped.action.kind, HealthActionKind::Manual);
            assert!(!action_allowed(shipped.id, HealthActionKind::Manual));
        }
    }
    assert!(action_allowed(
        AdviceRuleId::StorageGrowth,
        HealthActionKind::PruneAccessLog
    ));
    assert!(action_allowed(
        AdviceRuleId::StorageGrowth,
        HealthActionKind::PruneHealthSamples
    ));
    assert!(!action_allowed(
        AdviceRuleId::StorageGrowth,
        HealthActionKind::RequeueExpiredTasks
    ));
    assert!(!action_allowed(
        AdviceRuleId::TaskStuck,
        HealthActionKind::PruneExpiredCaches
    ));
}

#[test]
fn decide_enforces_mode_rule_confidence_active_and_expiry() {
    let cfg = Config::default();
    let storage_rule = rule(AdviceRuleId::StorageGrowth);
    let storage_resolved = resolved(&cfg, AdviceRuleId::StorageGrowth);
    let advice = health_advice(
        AdviceRuleId::StorageGrowth,
        None,
        HealthActionKind::PruneExpiredCaches,
        None,
    );
    let state = rule_state(&advice, true, 1.0);
    let mut inputs = ready_inputs();
    assert_eq!(
        decide(
            &advice,
            storage_rule,
            &storage_resolved,
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Ready
    );

    inputs.enabled = false;
    assert_eq!(
        decide(
            &advice,
            storage_rule,
            &storage_resolved,
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Skip(ActionReason::HealthDisabled)
    );
    inputs = ready_inputs();
    inputs.mode = HealthAdviceMode::Off;
    assert_eq!(
        decide(
            &advice,
            storage_rule,
            &storage_resolved,
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Skip(ActionReason::ModeOff)
    );
    inputs.mode = HealthAdviceMode::Advise;
    assert_eq!(
        decide(
            &advice,
            storage_rule,
            &storage_resolved,
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Skip(ActionReason::ModeAdvise)
    );

    inputs = ready_inputs();
    inputs.heavy_running = true;
    assert_eq!(
        decide(
            &advice,
            storage_rule,
            &storage_resolved,
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Defer(ActionReason::HeavyRunning)
    );

    let low = rule_state(&advice, true, 0.29);
    assert_eq!(
        decide(
            &advice,
            storage_rule,
            &storage_resolved,
            &low,
            &ready_inputs(),
            now()
        ),
        ActionDecision::Skip(ActionReason::LowConfidence)
    );
    let inactive = rule_state(&advice, false, 1.0);
    assert_eq!(
        decide(
            &advice,
            storage_rule,
            &storage_resolved,
            &inactive,
            &ready_inputs(),
            now()
        ),
        ActionDecision::Skip(ActionReason::NotActive)
    );
    let expired = health_advice(
        AdviceRuleId::StorageGrowth,
        None,
        HealthActionKind::PruneExpiredCaches,
        Some("2000-01-01T00:00:00Z"),
    );
    assert_eq!(
        decide(
            &expired,
            storage_rule,
            &storage_resolved,
            &state,
            &ready_inputs(),
            now()
        ),
        ActionDecision::Skip(ActionReason::Expired)
    );

    // A manual rule never gets an auto action, even with a whitelisted kind.
    let manual_advice = health_advice(
        AdviceRuleId::ReviewBacklog,
        None,
        HealthActionKind::Manual,
        None,
    );
    let manual_state = rule_state(&manual_advice, true, 1.0);
    assert_eq!(
        decide(
            &manual_advice,
            rule(AdviceRuleId::ReviewBacklog),
            &resolved(&cfg, AdviceRuleId::ReviewBacklog),
            &manual_state,
            &ready_inputs(),
            now()
        ),
        ActionDecision::Skip(ActionReason::NotAutoSafe)
    );

    // A storage action on a non-storage auto rule is a mismatch.
    let wrong = health_advice(
        AdviceRuleId::TaskStuck,
        None,
        HealthActionKind::PruneExpiredCaches,
        None,
    );
    assert_eq!(
        decide(
            &wrong,
            rule(AdviceRuleId::TaskStuck),
            &resolved(&cfg, AdviceRuleId::TaskStuck),
            &rule_state(&wrong, true, 1.0),
            &ready_inputs(),
            now()
        ),
        ActionDecision::Skip(ActionReason::ActionMismatch)
    );

    // Requeue is exempt from the heavy-task deferral.
    let task = health_advice(
        AdviceRuleId::TaskStuck,
        None,
        HealthActionKind::RequeueExpiredTasks,
        None,
    );
    inputs = ready_inputs();
    inputs.heavy_running = true;
    assert_eq!(
        decide(
            &task,
            rule(AdviceRuleId::TaskStuck),
            &resolved(&cfg, AdviceRuleId::TaskStuck),
            &rule_state(&task, true, 1.0),
            &inputs,
            now()
        ),
        ActionDecision::Ready
    );
}

#[test]
fn decide_gates_incremental_ingest() {
    let cfg = Config::default();
    let stale = health_advice(
        AdviceRuleId::StaleIndex,
        Some("ibis"),
        HealthActionKind::IncrementalIngest,
        None,
    );
    let state = rule_state(&stale, true, 1.0);
    let mut inputs = ready_inputs();

    inputs.ingest_allowed = false;
    assert_eq!(
        decide(
            &stale,
            rule(AdviceRuleId::StaleIndex),
            &resolved(&cfg, AdviceRuleId::StaleIndex),
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Skip(ActionReason::AutoIngestDisabled)
    );
    inputs = ready_inputs();
    inputs.ingest_available = false;
    assert_eq!(
        decide(
            &stale,
            rule(AdviceRuleId::StaleIndex),
            &resolved(&cfg, AdviceRuleId::StaleIndex),
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Skip(ActionReason::IngestUnavailable)
    );
    inputs = ready_inputs();
    inputs.ingest_applied_24h = 3;
    inputs.ingest_daily_cap = 3;
    assert_eq!(
        decide(
            &stale,
            rule(AdviceRuleId::StaleIndex),
            &resolved(&cfg, AdviceRuleId::StaleIndex),
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Skip(ActionReason::DailyCap)
    );
    inputs = ready_inputs();
    inputs.ingest_started_this_tick = true;
    assert_eq!(
        decide(
            &stale,
            rule(AdviceRuleId::StaleIndex),
            &resolved(&cfg, AdviceRuleId::StaleIndex),
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Defer(ActionReason::OneRepoPerTick)
    );
    inputs = ready_inputs();
    inputs.heavy_running = true;
    assert_eq!(
        decide(
            &stale,
            rule(AdviceRuleId::StaleIndex),
            &resolved(&cfg, AdviceRuleId::StaleIndex),
            &state,
            &inputs,
            now()
        ),
        ActionDecision::Defer(ActionReason::HeavyRunning)
    );
}

#[test]
fn requeue_eligibility_matches_the_sql_guards() {
    assert!(requeue_eligible(TaskStatus::Running, true, 0, 3, false));
    assert!(!requeue_eligible(TaskStatus::Running, true, 0, 3, true));
    assert!(!requeue_eligible(TaskStatus::Running, true, 3, 3, false));
    assert!(!requeue_eligible(TaskStatus::Running, false, 0, 3, false));
    assert!(!requeue_eligible(TaskStatus::Queued, true, 0, 3, false));
    assert!(!requeue_eligible(TaskStatus::Failed, true, 0, 3, false));

    let sql = requeue_expired_sql();
    assert!(sql.contains("cancel_requested = false"));
    assert!(sql.contains("recoveries < $max_recoveries"));
    assert!(sql.contains("lease_expires_at < time::now()"));
    assert!(sql.contains("recoveries = recoveries + 1"));
    assert!(!sql.contains("cancel_requested = true"));
    assert!(!sql.contains("'failed'"));
    assert!(!sql.contains("'cancelled'"));
}

#[test]
fn sql_uses_the_configured_ttls_and_retention() {
    let cfg = Config::default();
    let cache = cache_prune_sql(&cfg);
    assert!(cache.contains("2592000s"), "{cache}");
    assert!(cache.contains("604800s"), "{cache}");
    assert!(cache.contains("RETURN BEFORE"));
    let access = access_log_prune_sql(&cfg);
    assert!(access.contains("time::now() - 90d"), "{access}");
    assert!(access.contains("RETURN BEFORE"));
    let health = health_samples_prune_sql(&cfg);
    assert!(health.contains("time::now() - 30d"), "{health}");
    assert!(health.contains("time::now() - 7d"), "{health}");
    assert!(health.contains("RETURN BEFORE"));
}

#[tokio::test]
async fn dry_run_plans_without_mutation() {
    let fake = fake(
        vec![TestAdvice::new(
            AdviceRuleId::StorageGrowth,
            HealthActionKind::PruneExpiredCaches,
            KEY_A,
            None,
        )],
        &[("embedding_cache", 2), ("llm_response_cache", 1)],
        0.0,
    );
    let mut cfg = Config::default();
    cfg.health.advice.dry_run = true;
    let outcome = AutoSafeExecutor::new().run_once(&fake, &cfg, None).await;
    assert_eq!(outcome.reports.len(), 1);
    let report = &outcome.reports[0];
    assert_eq!(report.disposition, ActionDisposition::DryRun);
    assert_eq!(report.rows, 3);
    assert_eq!(report.before, 3.0);
    assert_eq!(report.after, 3.0);
    assert_eq!(report.verdict, OutcomeVerdict::Unknown);
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    assert_eq!(fake.advice_status(KEY_A), Some(AdviceStatus::Open));
    assert!(fake.applied().is_empty());
}

#[tokio::test]
async fn applied_action_writes_before_after_audit_and_is_idempotent() {
    let fake = fake(
        vec![TestAdvice::new(
            AdviceRuleId::StorageGrowth,
            HealthActionKind::PruneExpiredCaches,
            KEY_A,
            None,
        )],
        &[("embedding_cache", 2), ("llm_response_cache", 1)],
        0.0,
    );
    let cfg = Config::default();
    let executor = AutoSafeExecutor::new();
    let first = executor.run_once(&fake, &cfg, None).await;
    assert_eq!(first.reports.len(), 1);
    let report = &first.reports[0];
    assert_eq!(report.disposition, ActionDisposition::Applied);
    assert_eq!(report.rows, 3);
    assert_eq!(report.before, 3.0);
    assert_eq!(report.after, 0.0);
    assert_eq!(report.verdict, OutcomeVerdict::Improved);
    assert_eq!(fake.advice_status(KEY_A), Some(AdviceStatus::Applied));

    let applied = fake.applied();
    assert_eq!(applied.len(), 1);
    let Value::Object(outcome) = &applied[0].1 else {
        panic!("outcome object");
    };
    assert_eq!(rows::numeric_float(rows::field(outcome, "before")), 3.0);
    assert_eq!(rows::numeric_float(rows::field(outcome, "after")), 0.0);
    assert_eq!(rows::numeric_float(rows::field(outcome, "delta")), -3.0);
    assert_eq!(
        rows::scalar_string(rows::field(outcome, "verdict")),
        "improved"
    );
    assert_eq!(
        rows::scalar_string(rows::field(outcome, "applied_by")),
        AUTO_SAFE_ACTOR
    );

    let writes_after_first = fake.writes().len();
    let second = executor.run_once(&fake, &cfg, None).await;
    assert!(second.reports.is_empty(), "{:?}", second.reports);
    assert_eq!(fake.writes().len(), writes_after_first);
    assert_eq!(fake.applied().len(), 1);
}

#[tokio::test]
async fn zero_row_prune_is_audited_unchanged() {
    let fake = fake(
        vec![TestAdvice::new(
            AdviceRuleId::StorageGrowth,
            HealthActionKind::PruneExpiredCaches,
            KEY_A,
            None,
        )],
        &[],
        0.0,
    );
    let outcome = AutoSafeExecutor::new()
        .run_once(&fake, &Config::default(), None)
        .await;
    assert_eq!(outcome.reports.len(), 1);
    assert_eq!(outcome.reports[0].disposition, ActionDisposition::Applied);
    assert_eq!(outcome.reports[0].rows, 0);
    assert_eq!(outcome.reports[0].verdict, OutcomeVerdict::Unchanged);
}

#[tokio::test]
async fn requeue_action_writes_the_audit_and_zero_rows_stays_open() {
    let db = fake(
        vec![TestAdvice::new(
            AdviceRuleId::TaskStuck,
            HealthActionKind::RequeueExpiredTasks,
            KEY_B,
            None,
        )],
        &[("task", 1)],
        0.0,
    );
    let outcome = AutoSafeExecutor::new()
        .run_once(&db, &Config::default(), None)
        .await;
    assert_eq!(outcome.reports.len(), 1);
    assert_eq!(outcome.reports[0].disposition, ActionDisposition::Applied);
    assert_eq!(outcome.reports[0].rows, 1);
    assert_eq!(outcome.reports[0].before, 1.0);
    assert_eq!(outcome.reports[0].after, 0.0);
    assert_eq!(db.advice_status(KEY_B), Some(AdviceStatus::Applied));
    let applied = db.applied();
    let Value::Object(audit) = &applied[0].1 else {
        panic!("outcome object");
    };
    assert_eq!(
        rows::scalar_string(rows::field(audit, "metric")),
        "health.action.rows"
    );

    let empty = fake(
        vec![TestAdvice::new(
            AdviceRuleId::TaskStuck,
            HealthActionKind::RequeueExpiredTasks,
            KEY_C,
            None,
        )],
        &[("task", 0)],
        0.0,
    );
    let outcome = AutoSafeExecutor::new()
        .run_once(&empty, &Config::default(), None)
        .await;
    assert_eq!(outcome.reports.len(), 1);
    assert_eq!(outcome.reports[0].disposition, ActionDisposition::Skipped);
    assert_eq!(outcome.reports[0].reason, Some(ActionReason::NotDue));
    assert_eq!(empty.advice_status(KEY_C), Some(AdviceStatus::Open));
}

#[tokio::test]
async fn no_memory_mutation_and_only_whitelisted_write_targets() {
    let fake = fake(
        vec![
            TestAdvice::new(
                AdviceRuleId::StorageGrowth,
                HealthActionKind::PruneExpiredCaches,
                KEY_A,
                None,
            ),
            TestAdvice::new(
                AdviceRuleId::StorageGrowth,
                HealthActionKind::PruneAccessLog,
                KEY_B,
                None,
            ),
            TestAdvice::new(
                AdviceRuleId::StorageGrowth,
                HealthActionKind::PruneHealthSamples,
                KEY_C,
                None,
            ),
            TestAdvice::new(
                AdviceRuleId::TaskStuck,
                HealthActionKind::RequeueExpiredTasks,
                KEY_D,
                None,
            ),
            TestAdvice::new(
                AdviceRuleId::StaleIndex,
                HealthActionKind::IncrementalIngest,
                KEY_E,
                Some("ibis"),
            ),
        ],
        &[
            ("embedding_cache", 1),
            ("llm_response_cache", 1),
            ("memory_access", 2),
            ("metric_sample", 3),
            ("health_snapshot", 1),
            ("task", 1),
        ],
        0.0,
    );
    let sink = RecordingSink::default();
    let outcome = AutoSafeExecutor::new()
        .run_once(&fake, &Config::default(), Some(&sink))
        .await;
    assert_eq!(outcome.reports.len(), 5, "{:?}", outcome.reports);
    assert_eq!(sink.calls(), vec!["ibis".to_string()]);

    let allowed = [
        "embedding_cache",
        "llm_response_cache",
        "memory_access",
        "metric_sample",
        "health_snapshot",
        "task",
        "health_advice",
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    let mut targets = BTreeSet::new();
    for query in fake.queries() {
        for target in write_targets(&query) {
            targets.insert(target);
        }
    }
    for target in &targets {
        assert!(
            allowed.contains(target.as_str()),
            "unexpected write target {target}"
        );
    }
    assert!(!targets.contains("memory"));
    assert!(!targets.contains("reasoning"));
    assert!(!targets.contains("co_activated"));
    assert!(!targets.contains("review"));
}

#[tokio::test]
async fn ingest_is_one_repo_per_tick_and_respects_the_daily_cap() {
    let fake = fake(
        vec![
            TestAdvice::new(
                AdviceRuleId::StaleIndex,
                HealthActionKind::IncrementalIngest,
                KEY_A,
                Some("a"),
            ),
            TestAdvice::new(
                AdviceRuleId::StaleIndex,
                HealthActionKind::IncrementalIngest,
                KEY_B,
                Some("b"),
            ),
        ],
        &[],
        0.0,
    );
    let mut cfg = Config::default();
    cfg.health.advice.auto_ingest_max_per_day = 1;
    let sink = RecordingSink::default();
    let executor = AutoSafeExecutor::new();

    let first = executor.run_once(&fake, &cfg, Some(&sink)).await;
    assert_eq!(first.reports.len(), 2, "{:?}", first.reports);
    assert_eq!(first.reports[0].disposition, ActionDisposition::Applied);
    assert_eq!(first.reports[0].project.as_deref(), Some("a"));
    assert_eq!(first.reports[1].disposition, ActionDisposition::Deferred);
    assert_eq!(first.reports[1].reason, Some(ActionReason::OneRepoPerTick));
    assert_eq!(sink.calls(), vec!["a".to_string()]);

    let second = executor.run_once(&fake, &cfg, Some(&sink)).await;
    assert_eq!(second.reports.len(), 1, "{:?}", second.reports);
    assert_eq!(second.reports[0].disposition, ActionDisposition::Skipped);
    assert_eq!(second.reports[0].reason, Some(ActionReason::DailyCap));
    assert_eq!(sink.calls(), vec!["a".to_string()]);
}

#[tokio::test]
async fn ingest_unavailable_is_skipped_and_partial() {
    let fake = fake(
        vec![TestAdvice::new(
            AdviceRuleId::StaleIndex,
            HealthActionKind::IncrementalIngest,
            KEY_A,
            Some("ibis"),
        )],
        &[],
        0.0,
    );
    let outcome = AutoSafeExecutor::new()
        .run_once(&fake, &Config::default(), None)
        .await;
    assert_eq!(outcome.reports.len(), 1);
    assert_eq!(outcome.reports[0].disposition, ActionDisposition::Skipped);
    assert_eq!(
        outcome.reports[0].reason,
        Some(ActionReason::IngestUnavailable)
    );
    assert!(outcome.reports[0].partial);
    assert_eq!(fake.advice_status(KEY_A), Some(AdviceStatus::Open));
}

#[tokio::test]
async fn kill_switches_do_nothing() {
    for (enabled, mode) in [
        (false, HealthAdviceMode::AutoSafe),
        (true, HealthAdviceMode::Off),
        (true, HealthAdviceMode::Advise),
    ] {
        let fake = fake(
            vec![TestAdvice::new(
                AdviceRuleId::StorageGrowth,
                HealthActionKind::PruneExpiredCaches,
                KEY_A,
                None,
            )],
            &[("embedding_cache", 1)],
            0.0,
        );
        let mut cfg = Config::default();
        cfg.health.enabled = enabled;
        cfg.health.advice.mode = mode.as_str().to_string();
        let outcome = AutoSafeExecutor::new().run_once(&fake, &cfg, None).await;
        assert!(outcome.reports.is_empty());
        assert!(
            fake.queries().is_empty(),
            "no reads or writes when the switch is off"
        );
        assert_eq!(fake.advice_status(KEY_A), Some(AdviceStatus::Open));
    }
}

#[tokio::test]
async fn skipped_attempt_is_coalesced_for_the_cooldown_window() {
    let fake = fake(
        vec![TestAdvice::new(
            AdviceRuleId::StorageGrowth,
            HealthActionKind::PruneExpiredCaches,
            KEY_A,
            None,
        )
        .confidence(0.1)],
        &[("embedding_cache", 1)],
        0.0,
    );
    let executor = AutoSafeExecutor::new();
    let first = executor.run_once(&fake, &Config::default(), None).await;
    assert_eq!(first.reports.len(), 1);
    assert_eq!(first.reports[0].reason, Some(ActionReason::LowConfidence));
    let second = executor.run_once(&fake, &Config::default(), None).await;
    assert!(second.reports.is_empty());
    assert!(fake.writes().is_empty());
}
#[tokio::test]
async fn read_failure_is_fail_open() {
    let fake = fake(
        vec![TestAdvice::new(
            AdviceRuleId::StorageGrowth,
            HealthActionKind::PruneExpiredCaches,
            KEY_A,
            None,
        )],
        &[("embedding_cache", 1)],
        0.0,
    )
    .with_failure("FROM health_advice");
    let outcome = AutoSafeExecutor::new()
        .run_once(&fake, &Config::default(), None)
        .await;
    assert!(outcome.reports.is_empty());
    assert_eq!(fake.advice_status(KEY_A), Some(AdviceStatus::Open));
}

#[tokio::test]
async fn action_failure_leaves_the_advice_open() {
    let fake = fake(
        vec![TestAdvice::new(
            AdviceRuleId::StorageGrowth,
            HealthActionKind::PruneExpiredCaches,
            KEY_A,
            None,
        )],
        &[("embedding_cache", 1)],
        0.0,
    )
    .with_failure("DELETE embedding_cache");
    let outcome = AutoSafeExecutor::new()
        .run_once(&fake, &Config::default(), None)
        .await;
    assert_eq!(outcome.reports.len(), 1);
    assert_eq!(outcome.reports[0].disposition, ActionDisposition::Failed);
    assert_eq!(outcome.reports[0].reason, Some(ActionReason::DbError));
    assert_eq!(fake.advice_status(KEY_A), Some(AdviceStatus::Open));
    assert!(fake.applied().is_empty());
}
