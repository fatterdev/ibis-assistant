//! Daily decay sweep (`T3.5`): materializes the effective weight of
//! `memory`/`reasoning` nodes, marks `stale` only when a node falls below its
//! tier floor, folds the access log into `access_count`/`last_accessed_at`,
//! and ages the glial synapses (`co_activated`, `derived_from`).
//!
//! The pass is **idempotent**: `sweep_step` decays from the most recent stamp
//! and the sweep moves `last_decay_at` forward, so a second run at the same
//! clock is a no-op. Edges carry their own `last_decay_at` for the same
//! reason.
//!
//! The SQL is batched (`batch` rows per transaction) and the pure decisions
//! live in [`super::decay::sweep_step`] / [`super::synapse::decay_edge`]; this
//! module only loads rows, applies the decisions and writes the batch.

use std::collections::HashMap;
use std::time::Instant;

use ibis_db::executor::{Executor, Vars};
use ibis_db::tables::{MemoryTier, SynapseState};
use ibis_db::value::{Datetime, RecordId, Value, F64, I64};

use super::decay::{sweep_step, SweepNode};
use super::repo::{plain_record_id, CO_ACTIVATED_EDGE, DERIVED_FROM_EDGE};
use super::synapse::{decayed_glial_trace, decayed_weight, trace_of, weight_of};
use super::{DecaySettings, DynamicsSettings, SynapseSettings};
use crate::error::{Result, SearchError};
use crate::rows;
use crate::search::SearchService;

/// Default rows per transaction (§3.2 `T3.5`).
///
/// Tuned 2026-11-24: 500 rows (20 transactions on the 10k gate) measured
/// 2.0248 s, just over the <2 s gate. 1000 halves the round-trip/transaction
/// overhead without changing the per-row math; the gate is not weakened.
pub const DEFAULT_SWEEP_BATCH: usize = 1000;

/// What one sweep did (metrics + evidence for the eval gate).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SweepReport {
    pub memories_scanned: usize,
    pub memories_updated: usize,
    pub stale_marked: usize,
    pub pinned_skipped: usize,
    pub slow_skipped: usize,
    pub reasoning_scanned: usize,
    pub reasoning_updated: usize,
    pub edges_scanned: usize,
    pub edges_updated: usize,
    pub batches: usize,
    pub elapsed_ms: u128,
}

impl SweepReport {
    /// Merges a batch report into the pass total (kept for the eval runner).
    #[allow(dead_code)]
    fn merge(&mut self, other: SweepReport) {
        self.memories_scanned += other.memories_scanned;
        self.memories_updated += other.memories_updated;
        self.stale_marked += other.stale_marked;
        self.pinned_skipped += other.pinned_skipped;
        self.slow_skipped += other.slow_skipped;
        self.reasoning_scanned += other.reasoning_scanned;
        self.reasoning_updated += other.reasoning_updated;
        self.edges_scanned += other.edges_scanned;
        self.edges_updated += other.edges_updated;
        self.batches += other.batches;
    }
}

fn record_value(id: &str) -> Result<Value> {
    if !ibis_db::ids::is_safe_record_id(id) {
        return Err(SearchError::other(format!(
            "decay sweep: unsafe record id {id:?}"
        )));
    }
    let (table, key) = id
        .split_once(':')
        .ok_or_else(|| SearchError::other(format!("decay sweep: malformed record id {id:?}")))?;
    Ok(Value::RecordId(RecordId::new(
        table,
        key.trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}'),
    )))
}

fn record_array(ids: &[String]) -> Result<Value> {
    Ok(Value::from_t(
        ids.iter()
            .map(|id| record_value(id))
            .collect::<Result<Vec<_>>>()?,
    ))
}

fn datetime_of(value: &Value) -> Option<Datetime> {
    match value {
        Value::Datetime(dt) => Some(*dt),
        _ => None,
    }
}

fn string_of(value: &Value) -> String {
    rows::scalar_string(value)
}

fn float_of(value: &Value, default: f64) -> f64 {
    rows::numeric_float_opt(value).unwrap_or(default)
}

fn bool_of(value: &Value) -> bool {
    matches!(value, Value::Bool(true))
}

async fn table_ids(exec: &dyn Executor, sql: &str, what: &str) -> Result<Vec<String>> {
    let outcome = exec
        .execute(sql)
        .await
        .map_err(|e| SearchError::other(format!("decay sweep: {what} id scan: {e}")))?;
    Ok(rows::normalize_rows(&outcome)
        .unwrap_or_default()
        .iter()
        .map(rows::record_id)
        .filter(|id| !id.is_empty())
        .collect())
}

fn chunks(ids: &[String], size: usize) -> impl Iterator<Item = &[String]> {
    let size = size.max(1);
    ids.chunks(size)
}

/// One access-log update (only rows that actually have access rows).
struct AccessUpdate {
    id: String,
    count: i64,
    last: Datetime,
}

/// Access-log aggregates for one batch: `(count, max accessed_at)`.
fn access_stats(
    exec_outcome: &ibis_db::executor::QueryOutcome,
) -> HashMap<String, (i64, Datetime)> {
    let mut stats: HashMap<String, (i64, Datetime)> = HashMap::new();
    let rows_values = rows::normalize_rows(exec_outcome).unwrap_or_default();
    for row in rows::object_rows(&rows_values) {
        let id = rows::record_id(rows::field(row, "memory"));
        let Some(at) = datetime_of(rows::field(row, "accessed_at")) else {
            continue;
        };
        stats
            .entry(id)
            .and_modify(|(count, last)| {
                *count += 1;
                if at > *last {
                    *last = at;
                }
            })
            .or_insert((1, at));
    }
    stats
}

/// Access-log updates are small (only memories with new rows), so they stay
/// per-row; the expensive weight materialization is one bulk UPDATE per batch.
async fn apply_access_updates(
    exec: &dyn Executor,
    updates: &[AccessUpdate],
    residual_gamma: f64,
) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut vars = Vars::new();
    vars.insert("gamma".to_string(), Value::from_t(residual_gamma));
    let mut sql = String::from("BEGIN TRANSACTION;\n");
    for (index, update) in updates.iter().enumerate() {
        if !ibis_db::ids::is_safe_record_id(&update.id) {
            return Err(SearchError::other(format!(
                "decay sweep: unsafe access target {:?}",
                update.id
            )));
        }
        vars.insert(format!("c{index}"), Value::from_t(update.count));
        vars.insert(format!("la{index}"), Value::Datetime(update.last));
        // `memory_access` is pruned by `access_log.retention_days`; a full
        // recount must never lower the lifetime `access_count`. Keep the max
        // of the stored value and the retained-log count, and the newest
        // access stamp.
        sql.push_str(&format!(
            "UPDATE {} SET access_count = math::max([access_count, $c{index}]), \
             last_accessed_at = IF last_accessed_at = NONE OR last_accessed_at < $la{index} \
                 THEN $la{index} ELSE last_accessed_at END, \
             residual_surprise = math::max([0.0, residual_surprise * $gamma]);\n",
            update.id
        ));
    }
    sql.push_str("COMMIT TRANSACTION;");
    exec.smart_query(&sql, vars)
        .await
        .map_err(|e| SearchError::other(format!("decay sweep: access update: {e}")))?;
    Ok(())
}

/// One bulk materialization for a whole batch. The SQL mirrors
/// [`super::decay::sweep_step`] exactly: the most recent anchor, the access
/// boost, the tier floor, and `pinned → 1.0`. Keeping it in SQL is what makes
/// 10k rows fit the 2 s gate (one statement instead of 10k UPDATEs).
fn bulk_weight_sql(
    ids: &[String],
    settings: &DecaySettings,
    guard_status: bool,
) -> Result<(String, Vars)> {
    let mut vars = Vars::new();
    vars.insert("ids".to_string(), record_array(ids)?);
    vars.insert(
        "fast_floor".to_string(),
        Value::from_t(settings.tier_floor.fast),
    );
    vars.insert(
        "medium_floor".to_string(),
        Value::from_t(settings.tier_floor.medium),
    );
    vars.insert(
        "slow_floor".to_string(),
        Value::from_t(settings.tier_floor.slow),
    );
    vars.insert(
        "access_boost".to_string(),
        Value::from_t(settings.access_boost),
    );
    let guard = if guard_status {
        " WHERE status = 'current'"
    } else {
        ""
    };
    let age = super::decay_age_days_sql("0.0");
    let sql = format!(
        r#"UPDATE $ids SET
        relevance_weight = IF pinned THEN 1.0 ELSE math::max([
            (IF memory_tier = 'fast' THEN $fast_floor
             ELSE (IF memory_tier = 'slow' THEN $slow_floor
                   ELSE $medium_floor END) END),
            math::min([1.0, relevance_weight * math::pow(math::E,
                -(decay_rate / (1.0 + $access_boost * math::ln(1.0 + access_count))) *
                ({age})
            )])
        ]) END,
        last_decay_at = time::now(){guard};"#
    );
    Ok((sql, vars))
}

async fn apply_bulk_weights(
    exec: &dyn Executor,
    ids: &[String],
    settings: &DecaySettings,
    guard_status: bool,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let (sql, vars) = bulk_weight_sql(ids, settings, guard_status)?;
    exec.smart_query(&sql, vars)
        .await
        .map_err(|e| SearchError::other(format!("decay sweep: bulk weight update: {e}")))?;
    Ok(())
}

async fn apply_stale(exec: &dyn Executor, ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut vars = Vars::new();
    vars.insert("ids".to_string(), record_array(ids)?);
    exec.smart_query(
        "UPDATE $ids SET status = 'stale' WHERE status = 'current';",
        vars,
    )
    .await
    .map_err(|e| SearchError::other(format!("decay sweep: stale update: {e}")))?;
    Ok(())
}

async fn sweep_memories(
    exec: &dyn Executor,
    settings: &DecaySettings,
    residual_gamma: f64,
    batch: usize,
    report: &mut SweepReport,
) -> Result<()> {
    let ids = table_ids(
        exec,
        "SELECT VALUE id FROM memory WHERE status = 'current' ORDER BY id;",
        "memory",
    )
    .await?;
    // One probe: when the access log is empty, every batch would issue an
    // empty `memory_access` query. Skipping them keeps the 10k gate fast.
    let has_access_log = !table_ids(
        exec,
        "SELECT VALUE id FROM memory_access LIMIT 1;",
        "memory_access",
    )
    .await?
    .is_empty();
    for chunk in chunks(&ids, batch) {
        let mut vars = Vars::new();
        vars.insert("ids".to_string(), record_array(chunk)?);
        let outcome = exec
            .smart_query(
                "SELECT id, memory_tier, pinned, relevance_weight, decay_rate, access_count, \
                 last_accessed_at, last_decay_at, created_at, structural_state, status \
                 FROM memory WHERE id IN $ids;",
                vars.clone(),
            )
            .await
            .map_err(|e| SearchError::other(format!("decay sweep: memory batch: {e}")))?;
        let stats = if has_access_log {
            let access = exec
                .smart_query(
                    "SELECT memory, accessed_at FROM memory_access WHERE memory IN $ids;",
                    vars,
                )
                .await
                .map_err(|e| SearchError::other(format!("decay sweep: access batch: {e}")))?;
            access_stats(&access)
        } else {
            HashMap::new()
        };
        let now = Datetime::from(chrono::Utc::now());
        let mut batch_ids: Vec<String> = Vec::new();
        let mut access_updates: Vec<AccessUpdate> = Vec::new();
        let mut stale_ids: Vec<String> = Vec::new();
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        for row in rows::object_rows(&rows_values) {
            let id = rows::record_id(rows::field(row, "id"));
            if id.is_empty() {
                continue;
            }
            report.memories_scanned += 1;
            let tier = MemoryTier::parse(&string_of(rows::field(row, "memory_tier")));
            let pinned = bool_of(rows::field(row, "pinned"));
            let status = string_of(rows::field(row, "status"));
            // The access log is pruned by retention; never lower the lifetime
            // count or move the access stamp backwards.
            let row_count = float_of(rows::field(row, "access_count"), 0.0) as i64;
            let row_last = datetime_of(rows::field(row, "last_accessed_at"));
            let (log_count, log_last) = stats
                .get(&id)
                .map(|(count, last)| (*count, Some(*last)))
                .unwrap_or((0, None));
            let access_count = row_count.max(log_count);
            let last_accessed = match (row_last, log_last) {
                (Some(left), Some(right)) => Some(left.max(right)),
                (left, None) => left,
                (None, right) => right,
            };
            let node = SweepNode {
                tier,
                pinned,
                status: &status,
                relevance_weight: float_of(rows::field(row, "relevance_weight"), 1.0),
                decay_rate: float_of(rows::field(row, "decay_rate"), 0.02),
                access_count,
                last_accessed_at: last_accessed,
                last_decay_at: datetime_of(rows::field(row, "last_decay_at")),
                created_at: datetime_of(rows::field(row, "created_at")),
                structural_state: "",
            };
            let structural = string_of(rows::field(row, "structural_state"));
            let node = SweepNode {
                structural_state: structural.as_str(),
                ..node
            };
            let step = sweep_step(&node, now, settings);
            if !step.applies {
                continue;
            }
            if pinned {
                report.pinned_skipped += 1;
            }
            if tier == MemoryTier::Slow {
                report.slow_skipped += 1;
            }
            if let Some((count, last)) = stats.get(&id) {
                access_updates.push(AccessUpdate {
                    id: id.clone(),
                    count: *count,
                    last: *last,
                });
            }
            if step.stale {
                stale_ids.push(id.clone());
            }
            batch_ids.push(id);
        }
        report.memories_updated += batch_ids.len();
        report.stale_marked += stale_ids.len();
        // Access first so the bulk formula sees the refreshed count and the
        // most recent access anchor (same inputs the Rust decision used).
        apply_access_updates(exec, &access_updates, residual_gamma).await?;
        apply_bulk_weights(exec, &batch_ids, settings, true).await?;
        apply_stale(exec, &stale_ids).await?;
        report.batches += 1;
    }
    Ok(())
}

async fn sweep_reasoning(
    exec: &dyn Executor,
    settings: &DecaySettings,
    batch: usize,
    report: &mut SweepReport,
) -> Result<()> {
    let ids = table_ids(
        exec,
        "SELECT VALUE id FROM reasoning ORDER BY id;",
        "reasoning",
    )
    .await?;
    for chunk in chunks(&ids, batch) {
        let mut vars = Vars::new();
        vars.insert("ids".to_string(), record_array(chunk)?);
        let outcome = exec
            .smart_query(
                "SELECT id, memory_tier, pinned, relevance_weight, decay_rate, access_count, \
                 last_accessed_at, last_decay_at, created_at FROM reasoning WHERE id IN $ids;",
                vars,
            )
            .await
            .map_err(|e| SearchError::other(format!("decay sweep: reasoning batch: {e}")))?;
        let now = Datetime::from(chrono::Utc::now());
        let mut batch_ids: Vec<String> = Vec::new();
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        for row in rows::object_rows(&rows_values) {
            let id = rows::record_id(rows::field(row, "id"));
            if id.is_empty() {
                continue;
            }
            report.reasoning_scanned += 1;
            let tier = MemoryTier::parse(&string_of(rows::field(row, "memory_tier")));
            let pinned = bool_of(rows::field(row, "pinned"));
            let node = SweepNode {
                tier,
                pinned,
                status: "current",
                relevance_weight: float_of(rows::field(row, "relevance_weight"), 1.0),
                decay_rate: float_of(rows::field(row, "decay_rate"), 0.02),
                access_count: float_of(rows::field(row, "access_count"), 0.0) as i64,
                last_accessed_at: datetime_of(rows::field(row, "last_accessed_at")),
                last_decay_at: datetime_of(rows::field(row, "last_decay_at")),
                created_at: datetime_of(rows::field(row, "created_at")),
                structural_state: "",
            };
            let step = sweep_step(&node, now, settings);
            if step.applies {
                batch_ids.push(id);
            }
        }
        report.reasoning_updated += batch_ids.len();
        apply_bulk_weights(exec, &batch_ids, settings, false).await?;
        report.batches += 1;
    }
    Ok(())
}

async fn sweep_edges(
    exec: &dyn Executor,
    table: &str,
    settings: &SynapseSettings,
    batch: usize,
    report: &mut SweepReport,
) -> Result<()> {
    let ids = table_ids(
        exec,
        &format!("SELECT VALUE id FROM {table} ORDER BY id;"),
        table,
    )
    .await?;
    for chunk in chunks(&ids, batch) {
        let mut vars = Vars::new();
        vars.insert("ids".to_string(), record_array(chunk)?);
        let outcome = exec
            .smart_query(
                &format!(
                    "SELECT id, synaptic_weight, glial_trace, coactivation_count, \
                     last_coactivated_at, last_session_key, last_decay_at FROM {table} WHERE id IN $ids;"
                ),
                vars,
            )
            .await
            .map_err(|e| SearchError::other(format!("decay sweep: {table} batch: {e}")))?;
        let now = Datetime::from(chrono::Utc::now());
        let mut vars = Vars::new();
        let mut sql = String::from("BEGIN TRANSACTION;\n");
        let mut updates = 0usize;
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        for (index, row) in rows::object_rows(&rows_values).into_iter().enumerate() {
            let id = rows::record_id(rows::field(row, "id"));
            if id.is_empty() {
                continue;
            }
            report.edges_scanned += 1;
            // Weight decays from the last materialization (or the last
            // activity for a new edge); the glial trace was already aged to
            // `last_coactivated_at` by `coactivate`, so it must not be aged
            // over the same interval twice.
            let weight_anchor = datetime_of(rows::field(row, "last_decay_at"))
                .or_else(|| datetime_of(rows::field(row, "last_coactivated_at")));
            let trace_anchor = datetime_of(rows::field(row, "last_coactivated_at"))
                .or_else(|| datetime_of(rows::field(row, "last_decay_at")));
            let (Some(weight_anchor), Some(trace_anchor)) = (weight_anchor, trace_anchor) else {
                // A legacy edge with no event stamp has no decay clock; the
                // next co-activation stamps it.
                continue;
            };
            let weight_elapsed = now
                .into_inner()
                .signed_duration_since(weight_anchor.into_inner())
                .num_milliseconds() as f64
                / 1_000.0
                / 86_400.0;
            let trace_elapsed = now
                .into_inner()
                .signed_duration_since(trace_anchor.into_inner())
                .num_milliseconds() as f64
                / 1_000.0
                / 86_400.0;
            if !weight_elapsed.is_finite() || weight_elapsed <= 0.0 {
                continue;
            }
            let state = SynapseState {
                synaptic_weight: Some(F64(float_of(rows::field(row, "synaptic_weight"), 1.0))),
                glial_trace: Some(F64(float_of(rows::field(row, "glial_trace"), 0.0))),
                coactivation_count: Some(I64(
                    float_of(rows::field(row, "coactivation_count"), 1.0) as i64,
                )),
                last_coactivated_at: datetime_of(rows::field(row, "last_coactivated_at")),
                last_session_key: Some(string_of(rows::field(row, "last_session_key")))
                    .filter(|key| !key.is_empty()),
            };
            let weight = decayed_weight(
                weight_of(&state),
                trace_of(&state),
                weight_elapsed,
                settings,
            );
            let trace = decayed_glial_trace(
                trace_of(&state),
                if trace_elapsed.is_finite() {
                    trace_elapsed.max(0.0)
                } else {
                    0.0
                },
                settings.lambda_g,
            );
            vars.insert(format!("w{index}"), Value::from_t(weight));
            vars.insert(format!("g{index}"), Value::from_t(trace));
            sql.push_str(&format!(
                "UPDATE {id} SET synaptic_weight = $w{index}, glial_trace = $g{index}, \
                 last_decay_at = time::now();\n"
            ));
            updates += 1;
        }
        if updates == 0 {
            continue;
        }
        sql.push_str("COMMIT TRANSACTION;");
        exec.smart_query(&sql, vars)
            .await
            .map_err(|e| SearchError::other(format!("decay sweep: {table} update: {e}")))?;
        report.edges_updated += updates;
        report.batches += 1;
    }
    Ok(())
}

impl SearchService {
    /// Runs one daily decay sweep. The caller gates on
    /// `memory.dynamics.decay_sweep` + enforce; a disabled call is a no-op.
    pub async fn decay_sweep(&self, batch: usize) -> Result<SweepReport> {
        if !self.dynamics.is_enforce() || !self.dynamics.decay_sweep {
            return Ok(SweepReport::default());
        }
        let db = self.require_db()?;
        let settings: &DynamicsSettings = &self.dynamics;
        let batch = batch.max(1);
        let started = Instant::now();
        let mut report = SweepReport::default();
        sweep_memories(
            db.as_ref(),
            &settings.decay,
            settings.promotion_criteria.residual_gamma,
            batch,
            &mut report,
        )
        .await?;
        sweep_reasoning(db.as_ref(), &settings.decay, batch, &mut report).await?;
        sweep_edges(
            db.as_ref(),
            CO_ACTIVATED_EDGE,
            &settings.synapse,
            batch,
            &mut report,
        )
        .await?;
        sweep_edges(
            db.as_ref(),
            DERIVED_FROM_EDGE,
            &settings.synapse,
            batch,
            &mut report,
        )
        .await?;
        report.elapsed_ms = started.elapsed().as_millis();
        tracing::info!(
            target: "decay_sweep",
            memories = report.memories_scanned,
            updated = report.memories_updated,
            stale = report.stale_marked,
            reasoning = report.reasoning_scanned,
            edges = report.edges_updated,
            elapsed_ms = report.elapsed_ms,
            "decay_sweep_completed"
        );
        Ok(report)
    }
}

/// `plain_record_id` is re-exported here so the eval and tests can normalize
/// edge ids without importing the repository module.
pub fn plain_edge_id(id: &str) -> String {
    plain_record_id(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_db::value::Object;

    fn object(fields: &[(&str, Value)]) -> Object {
        let mut object = Object::new();
        for (key, value) in fields {
            object.insert((*key).to_string(), value.clone());
        }
        object
    }

    #[test]
    fn access_stats_counts_rows_and_keeps_the_latest() {
        let dt1 = Datetime::from(chrono::Utc::now() - chrono::Duration::days(2));
        let dt2 = Datetime::from(chrono::Utc::now());
        let outcome = ibis_db::executor::QueryOutcome::Single(Value::from_t(vec![
            Value::Object(object(&[
                ("memory", record_value("memory:m1").unwrap()),
                ("accessed_at", Value::Datetime(dt1)),
            ])),
            Value::Object(object(&[
                ("memory", record_value("memory:m1").unwrap()),
                ("accessed_at", Value::Datetime(dt2)),
            ])),
            Value::Object(object(&[
                ("memory", record_value("memory:m2").unwrap()),
                ("accessed_at", Value::Datetime(dt1)),
            ])),
        ]));
        let stats = access_stats(&outcome);
        assert_eq!(stats.get("memory:m1").map(|(c, _)| *c), Some(2));
        assert_eq!(stats.get("memory:m1").map(|(_, at)| *at), Some(dt2));
        assert_eq!(stats.get("memory:m2").map(|(c, _)| *c), Some(1));
    }

    #[test]
    fn bulk_weight_sql_binds_the_floors_and_the_access_boost() {
        let settings = crate::memory::dynamics::DecaySettings {
            default_rate: 0.02,
            access_boost: 0.15,
            structural_changed_factor: 0.25,
            structural_deleted_factor: 0.0,
            structural_unknown_factor: 0.75,
            min_weight: 0.15,
            tier_floor: crate::memory::dynamics::TierFloorSettings {
                fast: 0.05,
                medium: 0.20,
                slow: 0.60,
            },
        };
        let (sql, vars) =
            bulk_weight_sql(&["memory:m1".to_string()], &settings, true).expect("sql");
        assert!(sql.contains("UPDATE $ids SET"));
        assert!(sql.contains("IF pinned THEN 1.0"));
        assert!(sql.contains("WHERE status = 'current'"));
        assert!(sql.contains("last_decay_at = time::now()"));
        assert!(vars.contains_key("fast_floor"));
        assert!(vars.contains_key("medium_floor"));
        assert!(vars.contains_key("slow_floor"));
        assert!(vars.contains_key("access_boost"));
    }

    #[test]
    fn record_array_binds_typed_records() {
        let value = record_array(&["memory:m1".to_string(), "memory:m2".to_string()]).unwrap();
        let Value::Array(items) = value else {
            panic!("expected an array");
        };
        assert_eq!(items.len(), 2);
        assert!(matches!(items[0], Value::RecordId(_)));
    }

    #[test]
    fn record_value_rejects_unsafe_ids() {
        assert!(record_value("memory:m1; DROP").is_err());
        assert!(record_value("memory:m1").is_ok());
    }

    #[tokio::test]
    async fn shadow_decay_sweep_is_a_noop() {
        let mut service = crate::search::SearchService::new(None, None);
        service.dynamics = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: "shadow".to_string(),
                decay_sweep: ibis_core::config::MemoryDynamicsSubsystemConfig { enabled: true },
                ..Default::default()
            },
        );
        let report = service.decay_sweep(500).await.expect("noop");
        assert_eq!(report, SweepReport::default());
    }
}
