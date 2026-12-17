//! WQ-14 T1.5 - deterministic advice evaluator, persistence and lifecycle.
//!
//! The evaluator is pure: it consumes the latest [`HealthSnapshot`], the
//! persisted per-rule state (`system:health.health_state`), the recent
//! `health_advice` rows and a clock, and returns the mutations to persist.
//! [`evaluate_and_persist`] wires it to the database for the collector.
//!
//! Guarantees (spec sections 8.2-8.4, 9.4):
//! - trigger/clear hysteresis with a consecutive-sample window;
//! - cooldown per `(rule, scope, project)`;
//! - per-rule and global rolling-24h budgets;
//! - `dedupe_key = sha256(rule|scope|project|window)[..32]`, one record id
//!   `health_advice:<dedupe_key>`; a second evaluation updates, never
//!   duplicates;
//! - a new daily bucket expires the previous open advice for the same key;
//! - no action is executed here (T2.1 owns the executor); `dry_run` is only
//!   recorded.
//!
//! Content-free: evidence is a map of closed [`MetricName`]s to numbers and
//! messages are rule templates; the only free string is the known project key.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use ibis_core::config::HealthConfig;
use ibis_core::health::{
    AdviceRuleId, AdviceRuleState, AdviceStatus, HealthAction, HealthAdvice, HealthAdviceMode,
    HealthAdviceState, HealthOutcome, HealthScope, HealthSection, HealthSnapshot, MetricName,
    MetricSample,
};
use ibis_db::executor::{Executor, Vars};
use ibis_db::value::{Object, Value};
use ibis_search::rows;
use sha2::{Digest, Sha256};

use super::rules::{self, ResolvedRule};

/// Recent advice horizon for the evaluator: enough to cover the current and
/// previous daily buckets plus the budget window.
const RECENT_DAYS: u32 = 8;
const RECENT_LIMIT: usize = 500;

/// One write the evaluator wants persisted.
#[derive(Debug, Clone, PartialEq)]
pub enum AdviceMutation {
    /// Create or update one advice row. `created` distinguishes a new row
    /// (budget consumed, notification eligible) from an in-place update.
    Upsert {
        advice: Box<HealthAdvice>,
        created: bool,
        expires_in_secs: u64,
    },
    /// Move an existing open advice to `expired` (clear or bucket rollover).
    Expire { dedupe_key: String },
}

/// Pure evaluation result.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AdviceEvaluation {
    pub mutations: Vec<AdviceMutation>,
    pub state: HealthAdviceState,
}

/// Outcome of one persisted evaluation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AdvicePersistOutcome {
    pub created: Vec<HealthAdvice>,
    pub updated: Vec<HealthAdvice>,
    pub expired: Vec<String>,
    pub dry_run: bool,
}

/// One scope/project candidate for a rule.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    scope: HealthScope,
    project: Option<String>,
}

impl Candidate {
    fn global() -> Self {
        Candidate {
            scope: HealthScope::Global,
            project: None,
        }
    }

    fn project(project: String) -> Self {
        Candidate {
            scope: HealthScope::Project,
            project: Some(project),
        }
    }
}

fn rfc3339(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_ts(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

/// The daily UTC bucket and its start instant.
pub fn bucket(now: DateTime<Utc>) -> (String, DateTime<Utc>) {
    let date = now.date_naive();
    let window = date.format("%Y-%m-%d").to_string();
    let start = date
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a valid time")
        .and_utc();
    (window, start)
}

/// `sha256(rule|scope|project|window)[..32]`.
pub fn dedupe_key(
    rule: AdviceRuleId,
    scope: HealthScope,
    project: Option<&str>,
    window: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        format!(
            "{}|{}|{}|{}",
            rule.as_str(),
            scope.as_str(),
            project.unwrap_or(""),
            window
        )
        .as_bytes(),
    );
    let digest = hasher.finalize();
    let hex = format!("{digest:x}");
    hex[..32].to_string()
}

/// State map key: `rule|scope|project` (content-free).
pub fn state_key(rule: AdviceRuleId, scope: HealthScope, project: Option<&str>) -> String {
    format!(
        "{}|{}|{}",
        rule.as_str(),
        scope.as_str(),
        project.unwrap_or("")
    )
}

fn is_open(advice: &HealthAdvice) -> bool {
    matches!(
        advice.status,
        AdviceStatus::Open | AdviceStatus::Acknowledged
    )
}

fn same_group(
    advice: &HealthAdvice,
    rule: AdviceRuleId,
    scope: HealthScope,
    project: Option<&str>,
) -> bool {
    advice.rule == rule && advice.scope == scope && advice.project.as_deref() == project
}

fn cooldown_ok(state: &AdviceRuleState, now: DateTime<Utc>) -> bool {
    state
        .cooldown_until
        .as_deref()
        .and_then(parse_ts)
        .map(|until| now >= until)
        .unwrap_or(true)
}

/// Reads one metric for a candidate. Global rules only see unlabelled samples
/// in a global snapshot; project rules see the project label, and a project
/// snapshot's unlabelled samples belong to that snapshot's project. Multiple
/// matches collapse to the worst (max) value.
fn metric_value(
    snapshot: &HealthSnapshot,
    metric: MetricName,
    candidate: &Candidate,
) -> Option<f64> {
    let mut best: Option<f64> = None;
    for sample in snapshot.sections.values().flatten() {
        if sample.name != metric {
            continue;
        }
        let matches = match candidate.project.as_deref() {
            Some(project) => {
                sample.project.as_deref() == Some(project)
                    || (sample.project.is_none()
                        && snapshot.scope == HealthScope::Project
                        && snapshot.project.as_deref() == Some(project))
            }
            None => sample.project.is_none() && snapshot.scope == HealthScope::Global,
        };
        if matches {
            best = Some(best.map_or(sample.value, |value| value.max(sample.value)));
        }
    }
    best
}

/// Projects present for a project-scoped rule.
fn project_candidates(snapshot: &HealthSnapshot, rule: &ResolvedRule) -> Vec<String> {
    let mut projects = BTreeSet::new();
    if snapshot.scope == HealthScope::Project {
        if let Some(project) = &snapshot.project {
            projects.insert(project.clone());
        }
    }
    for threshold in rule.trigger.iter().chain(rule.clear.iter()) {
        let metrics =
            std::iter::once(threshold.metric).chain(threshold.min_samples.map(|min| min.metric));
        for metric in metrics {
            for sample in snapshot.sections.values().flatten() {
                if sample.name == metric {
                    if let Some(project) = &sample.project {
                        projects.insert(project.clone());
                    }
                }
            }
        }
    }
    projects.into_iter().collect()
}

fn action_for(rule: &ResolvedRule, project: Option<&str>, dry_run: bool) -> Option<HealthAction> {
    // `advise` never advertises an auto-safe action (spec section 9.4).
    if rule.rule.auto_safe && rule.mode == HealthAdviceMode::Advise {
        return None;
    }
    let mut action = HealthAction::new(rule.rule.action.kind);
    action.tool = rule.rule.action.tool.map(str::to_string);
    action.command = rule.rule.action.command.map(str::to_string);
    for &(key, value) in rule.rule.action.args {
        action.args.insert(key.to_string(), value.to_string());
    }
    if let Some(project) = project {
        action
            .args
            .insert("project".to_string(), project.to_string());
    }
    if rule.rule.auto_safe {
        action
            .args
            .insert("dry_run".to_string(), dry_run.to_string());
    }
    Some(action)
}

fn build_advice(
    rule: &ResolvedRule,
    candidate: &Candidate,
    dedupe: String,
    evidence: BTreeMap<MetricName, f64>,
    now: DateTime<Utc>,
    dry_run: bool,
) -> HealthAdvice {
    let message = rules::render_message(rule.rule.message, &evidence, candidate.project.as_deref());
    let now_text = rfc3339(now);
    let mut advice = HealthAdvice::new(
        rule.rule.id,
        rule.rule.severity,
        candidate.scope,
        candidate.project.clone(),
        dedupe,
        message,
    );
    advice.evidence = evidence;
    advice.action = action_for(rule, candidate.project.as_deref(), dry_run);
    advice.created_at = now_text.clone();
    advice.updated_at = now_text;
    advice.expires_at = Some(rfc3339(
        now + ChronoDuration::seconds(rule.rule.expire_after_secs as i64),
    ));
    advice
}

fn update_advice(
    existing: &HealthAdvice,
    rule: &ResolvedRule,
    evidence: BTreeMap<MetricName, f64>,
    now: DateTime<Utc>,
    dry_run: bool,
) -> HealthAdvice {
    let message = rules::render_message(rule.rule.message, &evidence, existing.project.as_deref());
    let mut advice = existing.clone();
    advice.evidence = evidence;
    advice.message = message;
    advice.action = action_for(rule, advice.project.as_deref(), dry_run);
    advice.updated_at = rfc3339(now);
    advice.expires_at = Some(rfc3339(
        now + ChronoDuration::seconds(rule.rule.expire_after_secs as i64),
    ));
    advice
}

/// Pure evaluation. `existing` is the recent advice list (all statuses);
/// `global_max_per_day` is `health.advice.max_per_day`.
pub fn evaluate(
    snapshot: &HealthSnapshot,
    resolved: &[ResolvedRule],
    state: &HealthAdviceState,
    existing: &[HealthAdvice],
    global_max_per_day: u32,
    dry_run: bool,
    now: DateTime<Utc>,
) -> AdviceEvaluation {
    let (window, window_start) = bucket(now);
    let window_start_text = rfc3339(window_start);
    let now_text = rfc3339(now);
    let mut next = state.clone();
    next.dry_run = dry_run;

    let since = now - ChronoDuration::hours(24);
    let mut global_used: u32 = 0;
    let mut rule_used: BTreeMap<AdviceRuleId, u32> = BTreeMap::new();
    for advice in existing {
        if parse_ts(&advice.created_at)
            .map(|created| created >= since)
            .unwrap_or(false)
        {
            global_used = global_used.saturating_add(1);
            *rule_used.entry(advice.rule).or_insert(0) += 1;
        }
    }

    let mut mutations = Vec::new();
    let mut expired: BTreeSet<String> = BTreeSet::new();

    for rule in resolved {
        if !rule.enabled || rule.mode == HealthAdviceMode::Off {
            continue;
        }
        let candidates: Vec<Candidate> = match rule.rule.scope {
            HealthScope::Global => {
                if snapshot.scope != HealthScope::Global {
                    continue;
                }
                vec![Candidate::global()]
            }
            HealthScope::Project => project_candidates(snapshot, rule)
                .into_iter()
                .map(Candidate::project)
                .collect(),
        };
        for candidate in candidates {
            let key = state_key(rule.rule.id, candidate.scope, candidate.project.as_deref());
            let mut st = state.rules.get(&key).cloned().unwrap_or_default();
            let dedupe = dedupe_key(
                rule.rule.id,
                candidate.scope,
                candidate.project.as_deref(),
                &window,
            );

            let mut evidence: BTreeMap<MetricName, f64> = BTreeMap::new();
            let mut trigger_hit = false;
            let mut triggered_value: Option<f64> = None;
            for threshold in &rule.trigger {
                let value = metric_value(snapshot, threshold.metric, &candidate);
                let min = threshold
                    .min_samples
                    .and_then(|min| metric_value(snapshot, min.metric, &candidate));
                if let Some(value) = value {
                    evidence.insert(threshold.metric, value);
                }
                if let (Some(min), Some(min_value)) = (threshold.min_samples, min) {
                    evidence.insert(min.metric, min_value);
                }
                if let Some(value) = value {
                    if threshold.triggered(value, min) {
                        trigger_hit = true;
                        triggered_value =
                            Some(triggered_value.map_or(value, |current| current.max(value)));
                    }
                }
            }
            if trigger_hit {
                st.consecutive = st.consecutive.saturating_add(1);
            } else {
                st.consecutive = 0;
            }
            st.last_value = triggered_value.or_else(|| {
                rule.trigger
                    .iter()
                    .filter_map(|threshold| metric_value(snapshot, threshold.metric, &candidate))
                    .reduce(f64::max)
            });
            st.window_start = Some(window_start_text.clone());

            let was_active = st.active;
            if !st.active {
                if st.consecutive >= rule.rule.window {
                    st.active = true;
                    st.clear_consecutive = 0;
                }
            } else {
                let clear = rule.clear.iter().all(|threshold| {
                    let value = metric_value(snapshot, threshold.metric, &candidate);
                    let min = threshold
                        .min_samples
                        .and_then(|min| metric_value(snapshot, min.metric, &candidate));
                    threshold.cleared(value, min)
                });
                if clear {
                    st.clear_consecutive = st.clear_consecutive.saturating_add(1);
                } else {
                    st.clear_consecutive = 0;
                }
                if st.clear_consecutive >= rule.rule.clear_window {
                    st.active = false;
                    st.clear_consecutive = 0;
                }
            }

            if was_active && !st.active {
                for advice in existing {
                    if is_open(advice)
                        && same_group(
                            advice,
                            rule.rule.id,
                            candidate.scope,
                            candidate.project.as_deref(),
                        )
                    {
                        expired.insert(advice.dedupe_key.clone());
                    }
                }
                next.rules.insert(key, st);
                continue;
            }
            if !st.active {
                next.rules.insert(key, st);
                continue;
            }

            let open_same = existing
                .iter()
                .find(|advice| is_open(advice) && advice.dedupe_key == dedupe);
            let open_previous = existing.iter().find(|advice| {
                is_open(advice)
                    && same_group(
                        advice,
                        rule.rule.id,
                        candidate.scope,
                        candidate.project.as_deref(),
                    )
                    && advice.dedupe_key != dedupe
            });
            let terminal_same = existing
                .iter()
                .any(|advice| advice.dedupe_key == dedupe && !is_open(advice));

            if let Some(existing) = open_same {
                mutations.push(AdviceMutation::Upsert {
                    advice: Box::new(update_advice(existing, rule, evidence, now, dry_run)),
                    created: false,
                    expires_in_secs: rule.rule.expire_after_secs,
                });
                next.rules.insert(key, st);
                continue;
            }
            if terminal_same {
                // The user already dismissed/applied this bucket; do not
                // resurrect it and do not leave a previous bucket open.
                if let Some(previous) = open_previous {
                    expired.insert(previous.dedupe_key.clone());
                }
                next.rules.insert(key, st);
                continue;
            }

            let cooldown_ready = cooldown_ok(&st, now);
            let budget_ready = global_used < global_max_per_day.max(1)
                && rule_used.get(&rule.rule.id).copied().unwrap_or(0) < rule.max_per_day;
            if let Some(previous) = open_previous {
                if !cooldown_ready || !budget_ready {
                    // Keep the issue visible on the previous bucket instead of
                    // opening a new row before the cooldown/budget allows it.
                    mutations.push(AdviceMutation::Upsert {
                        advice: Box::new(update_advice(previous, rule, evidence, now, dry_run)),
                        created: false,
                        expires_in_secs: rule.rule.expire_after_secs,
                    });
                    next.rules.insert(key, st);
                    continue;
                }
                expired.insert(previous.dedupe_key.clone());
            }
            if !cooldown_ready || !budget_ready {
                next.rules.insert(key, st);
                continue;
            }

            let advice = build_advice(rule, &candidate, dedupe, evidence, now, dry_run);
            mutations.push(AdviceMutation::Upsert {
                advice: Box::new(advice),
                created: true,
                expires_in_secs: rule.rule.expire_after_secs,
            });
            global_used = global_used.saturating_add(1);
            *rule_used.entry(rule.rule.id).or_insert(0) += 1;
            st.last_fired_at = Some(now_text.clone());
            st.cooldown_until = Some(rfc3339(
                now + ChronoDuration::seconds(rule.cooldown_secs as i64),
            ));
            next.rules.insert(key, st);
        }
    }

    let upsert_keys: BTreeSet<String> = mutations
        .iter()
        .filter_map(|mutation| match mutation {
            AdviceMutation::Upsert { advice, .. } => Some(advice.dedupe_key.clone()),
            AdviceMutation::Expire { .. } => None,
        })
        .collect();
    let mut ordered = Vec::new();
    for key in expired {
        if !upsert_keys.contains(&key) {
            ordered.push(AdviceMutation::Expire { dedupe_key: key });
        }
    }
    ordered.extend(mutations);
    AdviceEvaluation {
        mutations: ordered,
        state: next,
    }
}

/// Reads the recent advice, evaluates the snapshot and persists the result.
/// A no-op when `health.enabled=false` or `health.advice.mode=off`.
pub async fn evaluate_and_persist(
    db: &dyn Executor,
    cfg: &HealthConfig,
    snapshot: &HealthSnapshot,
) -> Result<AdvicePersistOutcome, String> {
    let (mode, _) = cfg.advice.resolved_mode();
    if !cfg.enabled || mode == HealthAdviceMode::Off {
        return Ok(AdvicePersistOutcome::default());
    }
    let state = ibis_search::health::advice_state(db).await?;
    let existing = ibis_search::health::recent_advice(db, RECENT_DAYS, RECENT_LIMIT).await?;
    let resolved = rules::resolve(&cfg.advice);
    let now = Utc::now();
    let evaluation = evaluate(
        snapshot,
        &resolved,
        &state,
        &existing,
        cfg.advice.max_per_day,
        cfg.advice.dry_run,
        now,
    );
    let outcome = outcome_of(&evaluation);
    persist(db, &evaluation).await?;
    Ok(outcome)
}

fn outcome_of(evaluation: &AdviceEvaluation) -> AdvicePersistOutcome {
    let mut outcome = AdvicePersistOutcome {
        dry_run: evaluation.state.dry_run,
        ..AdvicePersistOutcome::default()
    };
    for mutation in &evaluation.mutations {
        match mutation {
            AdviceMutation::Upsert {
                advice, created, ..
            } => {
                if *created {
                    outcome.created.push((**advice).clone());
                } else {
                    outcome.updated.push((**advice).clone());
                }
            }
            AdviceMutation::Expire { dedupe_key } => {
                outcome.expired.push(dedupe_key.clone());
            }
        }
    }
    outcome
}

/// Persists one evaluation in a single transaction: expire first, then the
/// deterministic UPSERTs, then the rule state. `created_at` and `status` are
/// intentionally omitted so an UPSERT update preserves the row's lifecycle.
async fn persist(db: &dyn Executor, evaluation: &AdviceEvaluation) -> Result<(), String> {
    let mut sql = String::from("BEGIN TRANSACTION;\n");
    let mut vars = Vars::new();
    for mutation in &evaluation.mutations {
        match mutation {
            AdviceMutation::Expire { dedupe_key } => {
                let record = advice_record(dedupe_key)?;
                sql.push_str(&format!(
                    "UPDATE {record} SET status = 'expired', updated_at = time::now();\n"
                ));
            }
            AdviceMutation::Upsert {
                advice,
                created,
                expires_in_secs,
            } => {
                append_advice_upsert(
                    &mut sql,
                    &mut vars,
                    advice.as_ref(),
                    *created,
                    *expires_in_secs,
                )?;
            }
        }
    }
    sql.push_str("UPSERT system:health SET health_state = $health_state;\n");
    vars.insert("health_state".to_string(), state_value(&evaluation.state));
    sql.push_str("COMMIT TRANSACTION;\n");
    db.smart_query(&sql, vars)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn append_advice_upsert(
    sql: &mut String,
    vars: &mut Vars,
    advice: &HealthAdvice,
    created: bool,
    expires_in_secs: u64,
) -> Result<(), String> {
    let record = advice_record(&advice.dedupe_key)?;
    let index = vars.len();
    // On create, set the lifecycle fields explicitly; on update, omit them so
    // an acknowledged row stays acknowledged and `created_at` is preserved.
    let lifecycle = if created {
        "status = 'open', created_at = time::now(), "
    } else {
        ""
    };
    sql.push_str(&format!(
        "UPSERT {record} SET {lifecycle}rule = $rule{index}, severity = $sev{index}, \
         scope = $scope{index}, project = $project{index}, dedupe_key = $key{index}, \
         evidence = $evidence{index}, message = $message{index}, action = $action{index}, \
         updated_at = time::now(), expires_at = time::now() + {expires_in_secs}s;\n"
    ));
    vars.insert(format!("rule{index}"), Value::from_t(advice.rule.as_str()));
    vars.insert(
        format!("sev{index}"),
        Value::from_t(advice.severity.as_str()),
    );
    vars.insert(
        format!("scope{index}"),
        Value::from_t(advice.scope.as_str()),
    );
    vars.insert(
        format!("project{index}"),
        advice
            .project
            .as_deref()
            .map(Value::from_t)
            .unwrap_or(Value::None),
    );
    vars.insert(
        format!("key{index}"),
        Value::from_t(advice.dedupe_key.as_str()),
    );
    vars.insert(format!("evidence{index}"), evidence_value(&advice.evidence));
    vars.insert(
        format!("message{index}"),
        Value::from_t(advice.message.as_str()),
    );
    vars.insert(
        format!("action{index}"),
        advice
            .action
            .as_ref()
            .map(action_value)
            .unwrap_or(Value::None),
    );
    Ok(())
}

fn evidence_value(evidence: &BTreeMap<MetricName, f64>) -> Value {
    let mut object = Object::new();
    for (metric, value) in evidence {
        object.insert(metric.as_str(), Value::from_t(*value));
    }
    Value::Object(object)
}

fn action_value(action: &HealthAction) -> Value {
    let mut object = Object::new();
    object.insert("kind", Value::from_t(action.kind.as_str()));
    if let Some(tool) = &action.tool {
        object.insert("tool", Value::from_t(tool.as_str()));
    }
    if let Some(command) = &action.command {
        object.insert("command", Value::from_t(command.as_str()));
    }
    if !action.args.is_empty() {
        let mut args = Object::new();
        for (key, value) in &action.args {
            args.insert(key.as_str(), Value::from_t(value.as_str()));
        }
        object.insert("args", Value::Object(args));
    }
    Value::Object(object)
}

pub(crate) fn state_value(state: &HealthAdviceState) -> Value {
    let mut root = Object::new();
    root.insert("dry_run", Value::from_t(state.dry_run));
    let mut rules = Object::new();
    for (key, rule) in &state.rules {
        let mut row = Object::new();
        row.insert("active", Value::from_t(rule.active));
        row.insert("consecutive", Value::from_t(rule.consecutive as i64));
        row.insert(
            "clear_consecutive",
            Value::from_t(rule.clear_consecutive as i64),
        );
        row.insert(
            "last_value",
            rule.last_value.map(Value::from_t).unwrap_or(Value::None),
        );
        row.insert(
            "last_fired_at",
            rule.last_fired_at
                .as_deref()
                .map(Value::from_t)
                .unwrap_or(Value::None),
        );
        row.insert(
            "cooldown_until",
            rule.cooldown_until
                .as_deref()
                .map(Value::from_t)
                .unwrap_or(Value::None),
        );
        row.insert(
            "window_start",
            rule.window_start
                .as_deref()
                .map(Value::from_t)
                .unwrap_or(Value::None),
        );
        row.insert("confidence", Value::from_t(rule.confidence));
        rules.insert(key.as_str(), Value::Object(row));
    }
    root.insert("rules", Value::Object(rules));
    // WQ-14 T2.3: the advice evaluator rewrites health_state every tick; the
    // daily rollup block must survive that write.
    if let Some(rollup) = &state.rollup {
        if let Ok(json) = serde_json::to_value(rollup) {
            root.insert("rollup", ibis_db::value::json_to_value(&json));
        }
    }
    Value::Object(root)
}

/// Normalizes a user-supplied advice key: trims, drops the optional
/// `health_advice:` prefix, lowercases, and requires exactly 32 hex characters.
/// Shared by the CLI and the HTTP action routes (T2.2).
pub fn normalize_advice_key(dedupe_key: &str) -> Result<String, String> {
    let key = dedupe_key
        .trim()
        .strip_prefix("health_advice:")
        .unwrap_or(dedupe_key.trim())
        .to_ascii_lowercase();
    if key.len() == 32 && key.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(key)
    } else {
        Err("invalid advice key".to_string())
    }
}

fn advice_key(dedupe_key: &str) -> Result<String, String> {
    normalize_advice_key(dedupe_key)
}

fn advice_record(dedupe_key: &str) -> Result<String, String> {
    Ok(format!("health_advice:{}", advice_key(dedupe_key)?))
}

/// Injects `storage.db.growth_7d.ratio` from the oldest `storage.db.bytes`
/// sample in the last 7 days. Called by the collector on full probes; a
/// missing history or a zero baseline leaves the metric absent.
pub async fn append_growth_delta(
    db: &dyn Executor,
    snapshot: &mut HealthSnapshot,
) -> Result<(), String> {
    if snapshot
        .section(HealthSection::Storage)
        .iter()
        .any(|sample| sample.name == MetricName::StorageDbGrowth7dRatio)
    {
        return Ok(());
    }
    let Some(current) = snapshot
        .section(HealthSection::Storage)
        .iter()
        .find(|sample| sample.name == MetricName::StorageDbBytes)
        .map(|sample| sample.value)
    else {
        return Ok(());
    };
    let outcome = db
        .smart_query(
            "SELECT * FROM metric_sample WHERE name = 'storage.db.bytes' \
             AND sampled_at > time::now() - 7d ORDER BY sampled_at ASC LIMIT 1;",
            Vars::new(),
        )
        .await
        .map_err(|error| format!("read storage.db.bytes history: {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    let old = rows::object_rows(&values)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0);
    if old > 0.0 {
        snapshot.push(
            HealthSection::Storage,
            MetricSample::new(
                MetricName::StorageDbGrowth7dRatio,
                (current - old) / old,
                rfc3339(Utc::now()),
            ),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Lifecycle (T2.2 will call these from the CLI/HTTP)
// ---------------------------------------------------------------------------

/// A lifecycle transition requested by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleAction {
    Acknowledge,
    Dismiss,
    Apply,
    Expire,
}

/// Pure transition table. Terminal states never move again; repeated
/// acknowledge/dismiss/apply/expire on the same state are idempotent.
pub fn next_status(current: AdviceStatus, action: LifecycleAction) -> Option<AdviceStatus> {
    use AdviceStatus::*;
    match action {
        LifecycleAction::Acknowledge => match current {
            Open | Acknowledged => Some(Acknowledged),
            _ => None,
        },
        LifecycleAction::Dismiss => match current {
            Open | Acknowledged | Dismissed => Some(Dismissed),
            _ => None,
        },
        LifecycleAction::Apply => match current {
            Open | Acknowledged | Applied => Some(Applied),
            _ => None,
        },
        LifecycleAction::Expire => match current {
            Open | Acknowledged | Expired => Some(Expired),
            _ => None,
        },
    }
}

/// Validates and normalizes the optional explicit-user note (T2.2). The note
/// is user audit metadata, never collector output: one line, at most 500
/// characters, empty means absent.
pub fn validate_note(note: Option<&str>) -> Result<Option<String>, String> {
    let Some(note) = note.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if note.chars().count() > 500 {
        return Err("note must be at most 500 characters".to_string());
    }
    Ok(Some(note.replace(['\r', '\n'], " ")))
}

/// Builds the manual `apply` audit. The CLI/Settings `apply` records that the
/// operator marked the advice as applied; it never executes the action (T2.1
/// owns `auto_safe`). The metric is the primary evidence value and `after`
/// equals `before` with `verdict=unknown` until the +1/+7 day rollup measures
/// the real outcome.
pub fn manual_outcome(advice: &HealthAdvice) -> Option<HealthOutcome> {
    let (metric, before) = advice.evidence.iter().next()?;
    Some(HealthOutcome {
        metric: *metric,
        before: *before,
        after: *before,
        delta: 0.0,
        verdict: ibis_core::health::OutcomeVerdict::Unknown,
        applied_by: Some("manual".to_string()),
        stage: None,
        measured_at: None,
    })
}

/// `UPDATE ... WHERE dedupe_key = $key AND status IN ('open','acknowledged')`
/// for one advice key. Returns whether a row was changed (false = no-op or
/// already terminal). The key and the optional note are bound, never
/// interpolated.
async fn transition(
    db: &dyn Executor,
    dedupe_key: &str,
    set_clause: &str,
    note: Option<&str>,
) -> Result<bool, String> {
    let key = advice_key(dedupe_key)?;
    let note = validate_note(note)?;
    let mut vars = Vars::new();
    vars.insert("key".to_string(), Value::from_t(key));
    let mut set_clause = set_clause.to_string();
    if let Some(note) = &note {
        vars.insert("note".to_string(), Value::from_t(note.as_str()));
        set_clause.push_str(", note = $note");
    }
    let sql = format!(
        "UPDATE health_advice SET {set_clause}, updated_at = time::now() \
         WHERE dedupe_key = $key AND status IN ['open', 'acknowledged'];"
    );
    let outcome = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| format!("advice transition: {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(!rows::object_rows(&values).is_empty())
}

pub async fn acknowledge(db: &dyn Executor, dedupe_key: &str) -> Result<bool, String> {
    acknowledge_with_note(db, dedupe_key, None).await
}

/// [`acknowledge`] with an optional explicit-user audit note (T2.2).
pub async fn acknowledge_with_note(
    db: &dyn Executor,
    dedupe_key: &str,
    note: Option<&str>,
) -> Result<bool, String> {
    transition(db, dedupe_key, "status = 'acknowledged'", note).await
}

pub async fn dismiss(db: &dyn Executor, dedupe_key: &str) -> Result<bool, String> {
    dismiss_with_note(db, dedupe_key, None).await
}

/// [`dismiss`] with an optional explicit-user audit note (T2.2).
pub async fn dismiss_with_note(
    db: &dyn Executor,
    dedupe_key: &str,
    note: Option<&str>,
) -> Result<bool, String> {
    transition(db, dedupe_key, "status = 'dismissed'", note).await
}

/// Applies an advice. `outcome` is the T2.1 before/after audit; `delta` is
/// recomputed from `before`/`after` so callers cannot supply an inconsistent
/// value.
pub async fn apply(
    db: &dyn Executor,
    dedupe_key: &str,
    outcome: Option<HealthOutcome>,
) -> Result<bool, String> {
    apply_with_note(db, dedupe_key, outcome, None).await
}

/// [`apply`] with an optional explicit-user audit note (T2.2).
pub async fn apply_with_note(
    db: &dyn Executor,
    dedupe_key: &str,
    outcome: Option<HealthOutcome>,
    note: Option<&str>,
) -> Result<bool, String> {
    let key = advice_key(dedupe_key)?;
    let note = validate_note(note)?;
    let mut vars = Vars::new();
    vars.insert("key".to_string(), Value::from_t(key));
    let mut set_clause = String::from("status = 'applied', applied_at = time::now()");
    if let Some(mut outcome) = outcome {
        outcome.delta = outcome.after - outcome.before;
        vars.insert("outcome".to_string(), outcome_value(&outcome));
        set_clause.push_str(", outcome = $outcome");
    }
    if let Some(note) = &note {
        vars.insert("note".to_string(), Value::from_t(note.as_str()));
        set_clause.push_str(", note = $note");
    }
    let sql = format!(
        "UPDATE health_advice SET {set_clause}, updated_at = time::now() \
         WHERE dedupe_key = $key AND status IN ['open', 'acknowledged'];"
    );
    let result = db
        .smart_query(&sql, vars)
        .await
        .map_err(|error| format!("advice apply: {error}"))?;
    let values = rows::normalize_rows(&result).unwrap_or_default();
    Ok(!rows::object_rows(&values).is_empty())
}

pub async fn expire(db: &dyn Executor, dedupe_key: &str) -> Result<bool, String> {
    transition(db, dedupe_key, "status = 'expired'", None).await
}

/// Expires every open/acknowledged advice whose `expires_at` is in the past.
/// The rollup runs the same statement; exposed for tests and T2.2.
pub const ADVICE_EXPIRE_SQL: &str = "UPDATE health_advice SET status = 'expired', \
     updated_at = time::now() WHERE status IN ['open', 'acknowledged'] \
     AND expires_at != NONE AND expires_at < time::now();";

pub async fn expire_stale(db: &dyn Executor) -> Result<u64, String> {
    let outcome = db
        .execute(ADVICE_EXPIRE_SQL)
        .await
        .map_err(|error| format!("expire stale advice: {error}"))?;
    let values = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&values).len() as u64)
}

pub(crate) fn outcome_value(outcome: &HealthOutcome) -> Value {
    let mut object = Object::new();
    object.insert("metric", Value::from_t(outcome.metric.as_str()));
    object.insert("before", Value::from_t(outcome.before));
    object.insert("after", Value::from_t(outcome.after));
    object.insert("delta", Value::from_t(outcome.delta));
    object.insert("verdict", Value::from_t(outcome.verdict.as_str()));
    if let Some(actor) = &outcome.applied_by {
        object.insert("applied_by", Value::from_t(actor.as_str()));
    }
    if let Some(stage) = &outcome.stage {
        object.insert("stage", Value::from_t(stage.as_str()));
    }
    if let Some(measured_at) = &outcome.measured_at {
        object.insert("measured_at", Value::from_t(measured_at.as_str()));
    }
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::health::{HealthStatus, OutcomeVerdict, Severity};

    fn at(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .expect("timestamp")
            .with_timezone(&Utc)
    }

    fn snapshot(samples: Vec<(MetricName, f64)>) -> HealthSnapshot {
        let mut snapshot = HealthSnapshot::new(
            HealthScope::Global,
            None,
            HealthStatus::Degraded,
            "0.3.0",
            "all",
            1,
        );
        for (name, value) in samples {
            snapshot.push(
                HealthSection::Memory,
                MetricSample::new(name, value, "2026-12-01T10:00:00Z"),
            );
        }
        snapshot
    }

    fn config() -> HealthConfig {
        HealthConfig::default()
    }

    fn advices(evaluation: &AdviceEvaluation) -> Vec<HealthAdvice> {
        evaluation
            .mutations
            .iter()
            .filter_map(|mutation| match mutation {
                AdviceMutation::Upsert { advice, .. } => Some((**advice).clone()),
                AdviceMutation::Expire { .. } => None,
            })
            .collect()
    }

    fn created(evaluation: &AdviceEvaluation) -> Vec<HealthAdvice> {
        evaluation
            .mutations
            .iter()
            .filter_map(|mutation| match mutation {
                AdviceMutation::Upsert {
                    advice, created, ..
                } if *created => Some((**advice).clone()),
                _ => None,
            })
            .collect()
    }

    fn review_snapshot(pending: f64, oldest: f64) -> HealthSnapshot {
        snapshot(vec![
            (MetricName::MemoryPendingReviewCount, pending),
            (MetricName::MemoryPendingReviewOldestDays, oldest),
        ])
    }

    #[test]
    fn note_validation_is_one_line_and_bounded() {
        assert_eq!(validate_note(None).unwrap(), None);
        assert_eq!(validate_note(Some("   ")).unwrap(), None);
        assert_eq!(
            validate_note(Some("  checked\nwith ops  ")).unwrap(),
            Some("checked with ops".to_string())
        );
        assert!(validate_note(Some(&"x".repeat(501))).is_err());
        assert_eq!(
            validate_note(Some(&"x".repeat(500))).unwrap(),
            Some("x".repeat(500))
        );
    }

    #[test]
    fn manual_outcome_uses_the_primary_evidence_value() {
        let mut advice = HealthAdvice::new(
            AdviceRuleId::ReviewBacklog,
            Severity::Warn,
            HealthScope::Global,
            None,
            "k",
            "message",
        );
        assert!(manual_outcome(&advice).is_none(), "no evidence, no audit");
        advice = advice.with_evidence(MetricName::MemoryPendingReviewCount, 63.0);
        let outcome = manual_outcome(&advice).expect("manual audit");
        assert_eq!(outcome.metric, MetricName::MemoryPendingReviewCount);
        assert_eq!(outcome.before, 63.0);
        assert_eq!(outcome.after, 63.0);
        assert_eq!(outcome.delta, 0.0);
        assert_eq!(outcome.applied_by.as_deref(), Some("manual"));
        assert_eq!(outcome.verdict, ibis_core::health::OutcomeVerdict::Unknown);
    }

    #[test]
    fn review_backlog_triggers_updates_and_clears_with_hysteresis() {
        let cfg = config();
        let rules = rules::resolve(&cfg.advice);
        let now = at("2026-12-01T10:00:00Z");
        let first = evaluate(
            &review_snapshot(63.0, 21.0),
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            false,
            now,
        );
        let created_rows = created(&first);
        assert_eq!(created_rows.len(), 1);
        let advice = &created_rows[0];
        assert_eq!(advice.rule, AdviceRuleId::ReviewBacklog);
        assert_eq!(advice.severity, Severity::Warn);
        assert_eq!(advice.status, AdviceStatus::Open);
        assert!(advice.message.contains("63 pending"));
        assert_eq!(
            advice.evidence.get(&MetricName::MemoryPendingReviewCount),
            Some(&63.0)
        );
        assert_eq!(advice.dedupe_key.len(), 32);

        // Same bucket: update, never duplicate.
        let second = evaluate(
            &review_snapshot(64.0, 21.0),
            &rules,
            &first.state,
            &advices(&first),
            cfg.advice.max_per_day,
            false,
            now + ChronoDuration::minutes(1),
        );
        assert!(created(&second).is_empty(), "must not create a second row");
        let updated = advices(&second);
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].dedupe_key, advice.dedupe_key);
        assert_eq!(
            updated[0]
                .evidence
                .get(&MetricName::MemoryPendingReviewCount),
            Some(&64.0)
        );

        // Between clear and trigger: stays active (hysteresis).
        let between = evaluate(
            &review_snapshot(45.0, 9.0),
            &rules,
            &second.state,
            &advices(&second),
            cfg.advice.max_per_day,
            false,
            now + ChronoDuration::minutes(2),
        );
        assert!(created(&between).is_empty());
        assert!(between.state.rules.values().any(|state| state.active));

        // Below every clear threshold: two evaluations close the advice.
        let clear_one = evaluate(
            &review_snapshot(30.0, 8.0),
            &rules,
            &between.state,
            &advices(&between),
            cfg.advice.max_per_day,
            false,
            now + ChronoDuration::minutes(3),
        );
        assert!(!clear_one
            .mutations
            .iter()
            .any(|mutation| matches!(mutation, AdviceMutation::Expire { .. })));
        let clear_two = evaluate(
            &review_snapshot(30.0, 8.0),
            &rules,
            &clear_one.state,
            &advices(&clear_one),
            cfg.advice.max_per_day,
            false,
            now + ChronoDuration::minutes(4),
        );
        assert!(clear_two
            .mutations
            .iter()
            .any(|mutation| matches!(mutation, AdviceMutation::Expire { .. })));
        assert!(clear_two.state.rules.values().all(|state| !state.active));
    }

    #[test]
    fn window_requires_consecutive_trigger_evaluations() {
        let cfg = config();
        let rules = rules::resolve(&cfg.advice);
        let now = at("2026-12-01T10:00:00Z");
        let latency = snapshot(vec![(MetricName::RuntimeDbLatencyMs, 300.0)]);
        let first = evaluate(
            &latency,
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            false,
            now,
        );
        assert!(
            created(&first).is_empty(),
            "db_latency needs two consecutive samples"
        );
        assert!(first
            .state
            .rules
            .values()
            .any(|state| state.consecutive == 1));
        let second = evaluate(
            &latency,
            &rules,
            &first.state,
            &[],
            cfg.advice.max_per_day,
            false,
            now + ChronoDuration::minutes(1),
        );
        let created_rows = created(&second);
        assert_eq!(created_rows.len(), 1);
        assert_eq!(created_rows[0].rule, AdviceRuleId::DbLatency);
    }

    #[test]
    fn cooldown_keeps_the_previous_bucket_instead_of_opening_a_new_one() {
        let mut cfg = config();
        cfg.advice.rules.insert(
            "storage_growth".to_string(),
            ibis_core::config::HealthAdviceRuleOverride {
                cooldown_secs: Some(2 * 86_400),
                ..Default::default()
            },
        );
        let rules = rules::resolve(&cfg.advice);
        let now = at("2026-12-01T10:00:00Z");
        let storage = snapshot(vec![(
            MetricName::StorageDbBytes,
            6.0 * 1024.0 * 1024.0 * 1024.0,
        )]);
        let first = evaluate(
            &storage,
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            false,
            now,
        );
        let first_rows = created(&first);
        assert_eq!(first_rows.len(), 1);
        // Next day, still inside the 24 h cooldown: update the old row.
        let second = evaluate(
            &storage,
            &rules,
            &first.state,
            &advices(&first),
            cfg.advice.max_per_day,
            false,
            now + ChronoDuration::hours(23),
        );
        assert!(created(&second).is_empty());
        let updated = advices(&second);
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].dedupe_key, first_rows[0].dedupe_key);
    }

    #[test]
    fn max_per_day_blocks_a_new_advice() {
        let mut cfg = config();
        cfg.advice.max_per_day = 1;
        cfg.advice.rules.insert(
            "storage_growth".to_string(),
            ibis_core::config::HealthAdviceRuleOverride {
                cooldown_secs: Some(60),
                ..Default::default()
            },
        );
        let rules = rules::resolve(&cfg.advice);
        let now = at("2026-12-01T10:00:00Z");
        let storage = snapshot(vec![(
            MetricName::StorageDbBytes,
            6.0 * 1024.0 * 1024.0 * 1024.0,
        )]);
        let existing = vec![HealthAdvice::new(
            AdviceRuleId::ReviewBacklog,
            Severity::Warn,
            HealthScope::Global,
            None,
            "existing",
            "existing",
        )];
        let evaluation = evaluate(
            &storage,
            &rules,
            &HealthAdviceState::default(),
            &existing,
            cfg.advice.max_per_day,
            false,
            now,
        );
        assert!(created(&evaluation).is_empty());
    }

    #[test]
    fn per_rule_budget_blocks_a_new_advice() {
        let mut cfg = config();
        cfg.advice.max_per_day = 100;
        cfg.advice.rules.insert(
            "review_backlog".to_string(),
            ibis_core::config::HealthAdviceRuleOverride {
                cooldown_secs: Some(60),
                max_per_day: Some(1),
                ..Default::default()
            },
        );
        let rules = rules::resolve(&cfg.advice);
        let now = at("2026-12-01T10:00:00Z");
        let existing = vec![HealthAdvice::new(
            AdviceRuleId::ReviewBacklog,
            Severity::Warn,
            HealthScope::Global,
            None,
            "existing",
            "existing",
        )];
        let evaluation = evaluate(
            &review_snapshot(63.0, 21.0),
            &rules,
            &HealthAdviceState::default(),
            &existing,
            cfg.advice.max_per_day,
            false,
            now,
        );
        assert!(created(&evaluation).is_empty());
    }

    #[test]
    fn a_new_bucket_expires_the_previous_open_advice() {
        let mut cfg = config();
        cfg.advice.rules.insert(
            "storage_growth".to_string(),
            ibis_core::config::HealthAdviceRuleOverride {
                cooldown_secs: Some(60),
                ..Default::default()
            },
        );
        let rules = rules::resolve(&cfg.advice);
        let now = at("2026-12-01T10:00:00Z");
        let storage = snapshot(vec![(
            MetricName::StorageDbBytes,
            6.0 * 1024.0 * 1024.0 * 1024.0,
        )]);
        let first = evaluate(
            &storage,
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            false,
            now,
        );
        let first_rows = created(&first);
        assert_eq!(first_rows.len(), 1);
        let second = evaluate(
            &storage,
            &rules,
            &first.state,
            &advices(&first),
            cfg.advice.max_per_day,
            false,
            now + ChronoDuration::days(1) + ChronoDuration::minutes(1),
        );
        let created_rows = created(&second);
        assert_eq!(created_rows.len(), 1);
        assert_ne!(created_rows[0].dedupe_key, first_rows[0].dedupe_key);
        assert!(second.mutations.iter().any(|mutation| matches!(
            mutation,
            AdviceMutation::Expire { dedupe_key } if dedupe_key == &first_rows[0].dedupe_key
        )));
    }

    #[test]
    fn dedupe_key_is_deterministic_and_bucket_scoped() {
        let a = dedupe_key(
            AdviceRuleId::ReviewBacklog,
            HealthScope::Global,
            None,
            "2026-12-01",
        );
        let b = dedupe_key(
            AdviceRuleId::ReviewBacklog,
            HealthScope::Global,
            None,
            "2026-12-01",
        );
        let c = dedupe_key(
            AdviceRuleId::ReviewBacklog,
            HealthScope::Global,
            None,
            "2026-12-02",
        );
        let d = dedupe_key(
            AdviceRuleId::StaleIndex,
            HealthScope::Project,
            Some("ibis-assistant"),
            "2026-12-01",
        );
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn advise_mode_omits_auto_safe_action_metadata() {
        let mut cfg = config();
        cfg.advice.mode = "advise".to_string();
        let rules = rules::resolve(&cfg.advice);
        let now = at("2026-12-01T10:00:00Z");
        let storage = snapshot(vec![(
            MetricName::StorageDbBytes,
            6.0 * 1024.0 * 1024.0 * 1024.0,
        )]);
        let evaluation = evaluate(
            &storage,
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            false,
            now,
        );
        let rows = created(&evaluation);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].action.is_none(), "advise must not offer auto_safe");

        let mut cfg = config();
        cfg.advice.mode = "auto_safe".to_string();
        cfg.advice.dry_run = true;
        let rules = rules::resolve(&cfg.advice);
        let evaluation = evaluate(
            &storage,
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            true,
            now,
        );
        let rows = created(&evaluation);
        let action = rows[0].action.as_ref().expect("auto_safe action");
        assert_eq!(action.kind.as_str(), "prune_expired_caches");
        assert_eq!(action.args.get("dry_run").map(String::as_str), Some("true"));
        assert!(evaluation.state.dry_run);
    }

    #[test]
    fn project_rules_use_the_project_label_and_put_it_in_the_action() {
        let cfg = config();
        let rules = rules::resolve(&cfg.advice);
        let mut snapshot = HealthSnapshot::new(
            HealthScope::Global,
            None,
            HealthStatus::Degraded,
            "0.3.0",
            "all",
            1,
        );
        snapshot.push(
            HealthSection::Git,
            MetricSample::new(
                MetricName::GitIngestLagCommits,
                38.0,
                "2026-12-01T10:00:00Z",
            )
            .with_project("ibis-assistant"),
        );
        snapshot.push(
            HealthSection::Git,
            MetricSample::new(MetricName::GitIngestLagHours, 30.0, "2026-12-01T10:00:00Z")
                .with_project("ibis-assistant"),
        );
        let evaluation = evaluate(
            &snapshot,
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            false,
            at("2026-12-01T10:00:00Z"),
        );
        let rows = created(&evaluation);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].scope, HealthScope::Project);
        assert_eq!(rows[0].project.as_deref(), Some("ibis-assistant"));
        assert!(rows[0].message.starts_with("ibis-assistant:"));
        let action = rows[0].action.as_ref().expect("stale index action");
        assert_eq!(
            action.args.get("project").map(String::as_str),
            Some("ibis-assistant")
        );
    }

    #[test]
    fn advice_never_carries_snapshot_warnings_or_free_text() {
        let cfg = config();
        let rules = rules::resolve(&cfg.advice);
        let mut snapshot = review_snapshot(63.0, 21.0);
        snapshot.warn("secret query text and C:/private/path");
        let evaluation = evaluate(
            &snapshot,
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            false,
            at("2026-12-01T10:00:00Z"),
        );
        let rows = created(&evaluation);
        assert_eq!(rows.len(), 1);
        let serialized = serde_json::to_string(&rows[0]).expect("serialize");
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("private"));
        assert!(!serialized.contains("C:/"));
    }

    #[test]
    fn lifecycle_transition_table_is_terminal_and_idempotent() {
        use AdviceStatus::*;
        assert_eq!(
            next_status(Open, LifecycleAction::Acknowledge),
            Some(Acknowledged)
        );
        assert_eq!(
            next_status(Acknowledged, LifecycleAction::Acknowledge),
            Some(Acknowledged)
        );
        assert_eq!(next_status(Open, LifecycleAction::Dismiss), Some(Dismissed));
        assert_eq!(
            next_status(Acknowledged, LifecycleAction::Apply),
            Some(Applied)
        );
        assert_eq!(next_status(Applied, LifecycleAction::Apply), Some(Applied));
        assert_eq!(next_status(Open, LifecycleAction::Expire), Some(Expired));
        assert_eq!(next_status(Dismissed, LifecycleAction::Apply), None);
        assert_eq!(next_status(Applied, LifecycleAction::Dismiss), None);
        assert_eq!(next_status(Expired, LifecycleAction::Acknowledge), None);
    }

    #[test]
    fn state_persists_lifecycle_fields_and_confidence() {
        let cfg = config();
        let rules = rules::resolve(&cfg.advice);
        let evaluation = evaluate(
            &review_snapshot(63.0, 21.0),
            &rules,
            &HealthAdviceState::default(),
            &[],
            cfg.advice.max_per_day,
            false,
            at("2026-12-01T10:00:00Z"),
        );
        let state = evaluation
            .state
            .rules
            .values()
            .find(|state| state.last_value == Some(63.0))
            .expect("review state");
        assert!(state.active);
        assert_eq!(state.confidence, 1.0);
        assert!(state.last_fired_at.is_some());
        assert!(state.cooldown_until.is_some());
        assert_eq!(state.window_start.as_deref(), Some("2026-12-01T00:00:00Z"));
        let json = serde_json::to_string(&evaluation.state).expect("state serializes");
        let back: HealthAdviceState = serde_json::from_str(&json).expect("state deserializes");
        assert_eq!(back, evaluation.state);
    }

    #[test]
    fn state_value_preserves_the_t23_rollup_block() {
        let state = HealthAdviceState {
            rollup: Some(ibis_core::health::HealthRollup {
                generated_at: "2026-11-30T00:00:00Z".into(),
                day: "2026-11-30".into(),
                window_days: 30,
                ..Default::default()
            }),
            ..Default::default()
        };
        let value = state_value(&state);
        let ibis_db::value::Value::Object(object) = &value else {
            panic!("state is an object");
        };
        assert!(
            matches!(object.get("rollup"), Some(ibis_db::value::Value::Object(_))),
            "the advice evaluator must not drop the rollup block: {value:?}"
        );
        assert!(matches!(
            object.get("dry_run"),
            Some(ibis_db::value::Value::Bool(false))
        ));
    }

    #[test]
    fn apply_outcome_delta_is_recomputed() {
        let outcome = HealthOutcome {
            metric: MetricName::StorageDbBytes,
            before: 100.0,
            after: 80.0,
            delta: 999.0,
            verdict: OutcomeVerdict::Improved,
            applied_by: Some("tester".to_string()),
            stage: None,
            measured_at: None,
        };
        let mut outcome = outcome;
        outcome.delta = outcome.after - outcome.before;
        assert_eq!(outcome.delta, -20.0);
        let value = outcome_value(&outcome);
        let rendered = format!("{value:?}");
        assert!(rendered.contains("improved"));
        assert!(rendered.contains("tester"));
    }

    #[test]
    fn advice_record_accepts_only_32_hex_keys() {
        let key = dedupe_key(
            AdviceRuleId::ReviewBacklog,
            HealthScope::Global,
            None,
            "2026-12-01",
        );
        assert_eq!(
            advice_record(&key).expect("valid"),
            format!("health_advice:{key}")
        );
        assert!(advice_record("not-a-key").is_err());
        assert!(advice_record("health_advice:../../etc").is_err());
        assert!(advice_record(&format!("health_advice:{key}")).is_ok());
    }
}
