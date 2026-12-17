//! Idempotent log-ingest batches and notification claim/lease (WQ-11 `T1.4`).
//!
//! Two independent defects from the T0.1 audit are closed here:
//!
//! 1. **Client retries duplicated anomalies.** The async endpoints echo the
//!    `Idempotency-Key` as `batch_id`; a retry of the same request used to
//!    enqueue/write the batch again. [`BatchStore`] keeps one
//!    `log_ingest_batch` row per `batch_id` (unique index, TTL): the first
//!    writer owns `pending`, the winner stores the 202 counts as `accepted`,
//!    and a replay reads them back instead of re-processing.
//! 2. **Two clients sent two digests.** `process_pending_notifications` used
//!    to `SELECT` then `DELETE`; two readers both saw the queue. The notifier
//!    now claims a bounded batch with `claimed_by`/`claim_expires_at` (lease)
//!    before sending; a second client finds no unclaimed rows. A crashed
//!    sender's claim expires and the rows become claimable again.
//!
//! The spool's append → `.done` crash window is a separate, file-layer
//! at-least-once property. It is documented in `spool.rs`; closing it would
//! need a durable ledger shared with the drainer, which is deliberately not
//! coupled to the DB here (the spool must work with no DB).
//!
//! SQL safety: the only interpolated identifier is the deterministic record id
//! (`log_ingest_batch:<sha256(batch_id)[..16]>`); every value rides `$vars`.

use std::sync::Arc;

use chrono::{Duration, Utc};
use ibis_db::executor::{vars, Executor, Vars};
use ibis_db::ids::format_record_id;
use ibis_db::schema::names as schema;
use ibis_db::value::{SurrealValue, I64};

/// One `log_ingest_batch` row (the replay payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBatch {
    pub accepted: usize,
    pub dropped: u64,
}

/// Outcome of [`LogIngestDedupe::begin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DedupeBegin {
    /// First writer (or a reclaimed failed/expired row): process the batch.
    New,
    /// The batch already completed; replay the stored 202 counts.
    Duplicate(StoredBatch),
    /// Another request owns the same `batch_id` and is still in flight.
    InProgress,
}

/// The handler-facing seam. Tests substitute an in-memory implementation; the
/// default is [`BatchStore`] over the live database.
#[async_trait::async_trait]
pub trait LogIngestDedupe: Send + Sync {
    async fn begin(
        &self,
        batch_id: &str,
        project: &str,
        source: &str,
    ) -> Result<DedupeBegin, String>;
    async fn complete(&self, batch_id: &str, accepted: usize, dropped: u64) -> Result<(), String>;
    async fn fail(&self, batch_id: &str) -> Result<(), String>;
}

/// Deterministic record id for one batch: `log_ingest_batch:<sha256(key)[..16]>`.
/// The batch id itself is already bounded/safe, but hashing keeps every id
/// inside the interpolatable alphabet even for a future producer.
pub fn batch_record_id(batch_id: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let digest = Sha256::digest(batch_id.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.truncate(16);
    format_record_id(schema::LOG_INGEST_BATCH, &hex)
}

/// DB-backed idempotency ledger. `ttl_secs` is the reclaim window
/// (`log_ingestion.coordination.idempotency_ttl_secs`, clamped by the config).
pub struct BatchStore {
    db: Arc<dyn Executor>,
    ttl_secs: u64,
}

impl BatchStore {
    pub fn new(db: Arc<dyn Executor>, ttl_secs: u64) -> Self {
        BatchStore {
            db,
            ttl_secs: ttl_secs.max(60),
        }
    }

    fn expires_at(&self) -> surrealdb::types::Datetime {
        surrealdb::types::Datetime::from(Utc::now() + Duration::seconds(self.ttl_secs as i64))
    }
}

/// One decoded `log_ingest_batch` row (only the fields the handler needs).
#[derive(Debug, Clone, SurrealValue)]
struct BatchRow {
    accepted: Option<I64>,
    dropped: Option<I64>,
    status: Option<String>,
}

fn is_duplicate_error(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("already exists")
        || message.contains("already contains")
        || message.contains("unique index")
        || message.contains("duplicate")
}

#[async_trait::async_trait]
impl LogIngestDedupe for BatchStore {
    async fn begin(
        &self,
        batch_id: &str,
        project: &str,
        source: &str,
    ) -> Result<DedupeBegin, String> {
        let id = batch_record_id(batch_id);
        let now = surrealdb::types::Datetime::from(Utc::now());
        let expires = self.expires_at();
        let create_sql = format!(
            "CREATE {id} SET batch_id = $batch_id, project = $project, source = $source, \
             accepted = 0, dropped = 0, status = 'pending', created_at = $now, expires_at = $expires;"
        );
        let create_vars = vars([
            ("batch_id", ibis_db::value::Value::from_t(batch_id)),
            ("project", ibis_db::value::Value::from_t(project)),
            ("source", ibis_db::value::Value::from_t(source)),
            ("now", ibis_db::value::Value::Datetime(now)),
            ("expires", ibis_db::value::Value::Datetime(expires)),
        ]);
        match self.db.smart_query(&create_sql, create_vars).await {
            Ok(_) => return Ok(DedupeBegin::New),
            Err(e) => {
                let message = e.to_string();
                if !is_duplicate_error(&message) {
                    return Err(format!("idempotency ledger create failed: {message}"));
                }
            }
        }

        // Existing row: reclaim a failed/expired one, otherwise inspect it.
        let reclaim_sql = format!(
            "UPDATE {id} SET status = 'pending', accepted = 0, dropped = 0, created_at = $now, \
             expires_at = $expires WHERE status = 'failed' OR expires_at = NONE OR expires_at < $now;"
        );
        let reclaim_vars = vars([
            ("now", ibis_db::value::Value::Datetime(now)),
            ("expires", ibis_db::value::Value::Datetime(expires)),
        ]);
        let reclaimed = self
            .db
            .smart_query(&reclaim_sql, reclaim_vars)
            .await
            .map_err(|e| format!("idempotency ledger reclaim failed: {e}"))?;
        let reclaimed_rows = reclaimed.rows::<BatchRow>(&reclaim_sql).unwrap_or_default();
        if !reclaimed_rows.is_empty() {
            return Ok(DedupeBegin::New);
        }

        let select_sql = format!("SELECT accepted, dropped, status FROM {id};");
        let rows: Vec<BatchRow> = self
            .db
            .smart_query(&select_sql, Vars::new())
            .await
            .map_err(|e| format!("idempotency ledger read failed: {e}"))?
            .rows(&select_sql)
            .map_err(|e| format!("idempotency ledger decode failed: {e}"))?;
        let Some(row) = rows.first() else {
            // The row vanished between the duplicate error and the read
            // (TTL sweep): the caller may retry as a fresh request.
            return Ok(DedupeBegin::InProgress);
        };
        match row.status.as_deref().unwrap_or("pending") {
            "accepted" => Ok(DedupeBegin::Duplicate(StoredBatch {
                accepted: row.accepted.map(|v| v.get().max(0) as usize).unwrap_or(0),
                dropped: row.dropped.map(|v| v.get().max(0) as u64).unwrap_or(0),
            })),
            "failed" => {
                // Lost the reclaim race; the other writer owns it now.
                Ok(DedupeBegin::InProgress)
            }
            _ => Ok(DedupeBegin::InProgress),
        }
    }

    async fn complete(&self, batch_id: &str, accepted: usize, dropped: u64) -> Result<(), String> {
        let id = batch_record_id(batch_id);
        let sql = format!(
            "UPDATE {id} SET status = 'accepted', accepted = $accepted, dropped = $dropped;"
        );
        self.db
            .smart_query(
                &sql,
                vars([
                    ("accepted", ibis_db::value::Value::from_t(accepted as i64)),
                    ("dropped", ibis_db::value::Value::from_t(dropped as i64)),
                ]),
            )
            .await
            .map(|_| ())
            .map_err(|e| format!("idempotency ledger complete failed: {e}"))
    }

    async fn fail(&self, batch_id: &str) -> Result<(), String> {
        let id = batch_record_id(batch_id);
        let sql = format!("UPDATE {id} SET status = 'failed';");
        self.db
            .execute(&sql)
            .await
            .map(|_| ())
            .map_err(|e| format!("idempotency ledger fail failed: {e}"))
    }
}

/// Removes expired ledger rows. Best-effort: the reclaim predicate already
/// ignores them, so a failed sweep only costs storage.
pub async fn sweep_expired_batches(db: &dyn Executor) -> Result<usize, String> {
    let sql = format!(
        "DELETE {} WHERE expires_at != NONE AND expires_at < time::now();",
        schema::LOG_INGEST_BATCH
    );
    let outcome = db
        .execute(&sql)
        .await
        .map_err(|e| format!("idempotency ledger sweep failed: {e}"))?;
    Ok(outcome.rows::<BatchRow>(&sql).map(|r| r.len()).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_record_id_is_deterministic_and_safe() {
        let id = batch_record_id("batch-42");
        assert_eq!(id, batch_record_id("batch-42"));
        assert_ne!(id, batch_record_id("batch-43"));
        assert!(id.starts_with("log_ingest_batch:"));
        let key = id
            .split_once(':')
            .unwrap()
            .1
            .trim_matches(|c| matches!(c, '?' | '⟨' | '⟩'));
        assert_eq!(key.len(), 16);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(ibis_db::ids::is_safe_record_id(&id));
    }

    #[test]
    fn duplicate_errors_are_recognized() {
        assert!(is_duplicate_error(
            "Database record `log_ingest_batch:abc` already exists"
        ));
        assert!(is_duplicate_error(
            "Database index `log_ingest_batch_id` already contains 'x'"
        ));
        assert!(is_duplicate_error("unique index violation"));
        assert!(!is_duplicate_error("connection refused"));
    }

    #[test]
    fn stored_batch_equality_is_value_based() {
        assert_eq!(
            DedupeBegin::Duplicate(StoredBatch {
                accepted: 3,
                dropped: 1
            }),
            DedupeBegin::Duplicate(StoredBatch {
                accepted: 3,
                dropped: 1
            })
        );
    }
}
