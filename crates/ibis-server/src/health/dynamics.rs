//! `ibis dynamics report` (WQ-14 T0.2): read-only WQ-9 metrics.
//!
//! The report reads `memory_access`, `co_activated`, `memory` and `task`. It
//! prints ids/counts only: no query text, no memory content and no paths.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use ibis_db::executor::Executor;

use super::probe::{grouped, scalar};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DynamicsReport {
    pub generated_at: String,
    pub window_days: u32,
    pub status: String,
    pub access: AccessSection,
    pub co_activation: CoActivationSection,
    pub memory: MemorySection,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AccessSection {
    pub events: f64,
    pub distinct_memories: f64,
    pub distinct_sessions: f64,
    pub top_memories: Vec<TopMemory>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TopMemory {
    pub memory: String,
    pub hits: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct CoActivationSection {
    pub edges: f64,
    pub total_coactivations: f64,
    pub avg_synaptic_weight: f64,
    pub avg_glial_trace: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct MemorySection {
    pub total: f64,
    pub by_tier: BTreeMap<String, f64>,
    pub pinned: f64,
    pub never_accessed: f64,
    pub avg_access_count: f64,
    pub max_access_count: f64,
    pub slow_current: f64,
    pub decayed: f64,
    pub reflections_total: f64,
    pub reflections_completed: f64,
    pub avg_surprise: f64,
    pub avg_momentum: f64,
}

fn safe_warning(label: &str, error: &str) -> String {
    format!("{label}: {}", ibis_core::health::sanitize_text(error, 200))
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

async fn count(db: &dyn Executor, sql: &str) -> Result<f64, String> {
    scalar(db, sql).await
}

async fn group_count(db: &dyn Executor, sql: &str) -> Result<Vec<(String, f64)>, String> {
    grouped(db, sql).await
}

/// Collects the report. A failed query becomes a warning; the function never
/// fails the CLI.
pub async fn collect(db: &dyn Executor, since_days: u32) -> DynamicsReport {
    let window_days = since_days.clamp(1, 365);
    let window = format!("{window_days}d");
    let mut report = DynamicsReport {
        generated_at: now_rfc3339(),
        window_days,
        status: "ok".to_string(),
        access: AccessSection::default(),
        co_activation: CoActivationSection::default(),
        memory: MemorySection::default(),
        warnings: Vec::new(),
    };

    macro_rules! probe {
        ($field:expr, $sql:expr) => {
            match count(db, $sql).await {
                Ok(value) => {
                    let target = &mut $field;
                    *target = value;
                }
                Err(error) => report
                    .warnings
                    .push(safe_warning(stringify!($field), &error)),
            }
        };
    }

    probe!(
        report.access.events,
        &format!(
            "SELECT count() AS value FROM memory_access WHERE accessed_at > time::now() - {window} GROUP ALL;"
        )
    );
    match group_count(
        db,
        &format!(
            "SELECT memory AS key FROM memory_access WHERE accessed_at > time::now() - {window} GROUP BY memory LIMIT 100000;"
        ),
    )
    .await
    {
        Ok(rows) => report.access.distinct_memories = rows.len() as f64,
        Err(error) => report
            .warnings
            .push(safe_warning("access.distinct_memories", &error)),
    }
    match group_count(
        db,
        &format!(
            "SELECT session_key AS key FROM memory_access WHERE accessed_at > time::now() - {window} AND session_key != NONE GROUP BY session_key LIMIT 100000;"
        ),
    )
    .await
    {
        Ok(rows) => report.access.distinct_sessions = rows.len() as f64,
        Err(error) => report
            .warnings
            .push(safe_warning("access.distinct_sessions", &error)),
    }
    match group_count(
        db,
        &format!(
            "SELECT memory AS key, count() AS value FROM memory_access WHERE accessed_at > time::now() - {window} GROUP BY memory ORDER BY value DESC LIMIT 10;"
        ),
    )
    .await
    {
        Ok(rows) => {
            report.access.top_memories = rows
                .into_iter()
                .map(|(memory, hits)| TopMemory { memory, hits })
                .collect();
        }
        Err(error) => report
            .warnings
            .push(safe_warning("access.top_memories", &error)),
    }

    probe!(
        report.co_activation.edges,
        "SELECT count() AS value FROM co_activated GROUP ALL;"
    );
    probe!(
        report.co_activation.total_coactivations,
        "SELECT math::sum(coactivation_count) AS value FROM co_activated GROUP ALL;"
    );
    probe!(
        report.co_activation.avg_synaptic_weight,
        "SELECT math::mean(synaptic_weight) AS value FROM co_activated GROUP ALL;"
    );
    probe!(
        report.co_activation.avg_glial_trace,
        "SELECT math::mean(glial_trace) AS value FROM co_activated GROUP ALL;"
    );

    probe!(
        report.memory.total,
        "SELECT count() AS value FROM memory GROUP ALL;"
    );
    match group_count(
        db,
        "SELECT memory_tier AS key, count() AS value FROM memory GROUP BY memory_tier;",
    )
    .await
    {
        Ok(rows) => {
            report.memory.by_tier = rows.into_iter().collect();
        }
        Err(error) => report.warnings.push(safe_warning("memory.by_tier", &error)),
    }
    probe!(
        report.memory.pinned,
        "SELECT count() AS value FROM memory WHERE dynamics.pinned = true GROUP ALL;"
    );
    probe!(
        report.memory.never_accessed,
        "SELECT count() AS value FROM memory WHERE dynamics.access_count = 0 OR dynamics.access_count = NONE GROUP ALL;"
    );
    probe!(
        report.memory.avg_access_count,
        "SELECT math::mean(dynamics.access_count) AS value FROM memory WHERE dynamics.access_count != NONE GROUP ALL;"
    );
    probe!(
        report.memory.max_access_count,
        "SELECT math::max(dynamics.access_count) AS value FROM memory WHERE dynamics.access_count != NONE GROUP ALL;"
    );
    probe!(
        report.memory.slow_current,
        "SELECT count() AS value FROM memory WHERE memory_tier = 'slow' AND status = 'current' GROUP ALL;"
    );
    probe!(
        report.memory.decayed,
        "SELECT count() AS value FROM memory WHERE dynamics.last_decay_at != NONE GROUP ALL;"
    );
    probe!(
        report.memory.reflections_total,
        "SELECT count() AS value FROM task WHERE kind = 'memory_reflect' GROUP ALL;"
    );
    probe!(
        report.memory.reflections_completed,
        "SELECT count() AS value FROM task WHERE kind = 'memory_reflect' AND status = 'completed' GROUP ALL;"
    );
    probe!(
        report.memory.avg_surprise,
        "SELECT math::mean(dynamics.surprise_score) AS value FROM memory WHERE dynamics.surprise_score != NONE GROUP ALL;"
    );
    probe!(
        report.memory.avg_momentum,
        "SELECT math::mean(dynamics.momentum_acc) AS value FROM memory WHERE dynamics.momentum_acc != NONE GROUP ALL;"
    );

    if !report.warnings.is_empty() {
        report.status = "degraded".to_string();
    }
    report
}
