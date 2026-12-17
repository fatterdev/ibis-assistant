//! WQ-10 T1.2 — `runtime_lease`: coarse runtime leases with epoch fencing.
//!
//! One record per duty (`runtime_lease:⟨schema⟩`), SCHEMAFULL per spec §3.3.
//! Every time comes from the database (`time::now()`), never from the local
//! clock, so a client with a skewed clock can neither steal nor extend a lease.
//!
//! Fencing: every acquisition increments `epoch`; heartbeat and release are
//! conditional on `owner = $owner AND epoch = $epoch`, so a client that lost
//! the lease can never write to it again (zero rows = lease lost).
//!
//! Acquire never inspects error strings: the `UPDATE` fast path covers an
//! existing record (expired, never held, or already ours); when it touches
//! nothing the record is read to tell "absent" (CREATE) from "held by another
//! owner" (not acquired). A CREATE that loses the create race is retried once
//! as an `UPDATE`, and the outcome is decided by rows, not by the message.
//!
//! Scope: this module ships the table plus the generic
//! acquire/heartbeat/release/read primitives T1.2 needs for the `schema` duty.
//! T2.1 adds the `runtime` peer table and duty gating on top; the
//! `runtime_lease` DDL lands here because the schema bootstrap is its first
//! real consumer.

use crate::error::DbError;
use crate::executor::{Executor, Vars};
use crate::ids::{format_record_id, is_safe_record_id};
use crate::value::{Datetime, Object, RecordId, RecordIdKey, SurrealValue, Value, I64};

/// The lease table (one record per duty).
pub const TABLE: &str = "runtime_lease";
/// The schema/migration duty: the only duty T1.2 gates.
pub const SCHEMA_DUTY: &str = "schema";

/// `runtime_lease` DDL (spec §3.3). Additive and idempotent: safe to re-run on
/// every boot and harmless on stores that never enable leases.
pub const DDL: &[&str] = &[
    "DEFINE TABLE IF NOT EXISTS runtime_lease SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS owner ON TABLE runtime_lease TYPE string;",
    "DEFINE FIELD IF NOT EXISTS epoch ON TABLE runtime_lease TYPE int DEFAULT 0;",
    "DEFINE FIELD IF NOT EXISTS expires_at ON TABLE runtime_lease TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS heartbeat_at ON TABLE runtime_lease TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS metadata ON TABLE runtime_lease TYPE option<object> FLEXIBLE;",
];

/// One lease record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    /// Duty name (the record key).
    pub duty: String,
    /// Current holder.
    pub owner: String,
    /// Fencing token: incremented on every acquisition.
    pub epoch: i64,
    /// `time::now()` at acquisition/heartbeat plus the lease TTL.
    pub expires_at: Option<Datetime>,
    /// `time::now()` of the last heartbeat (or acquisition).
    pub heartbeat_at: Option<Datetime>,
}

/// Row projection for reads and `RETURN AFTER` results.
#[derive(Debug, SurrealValue)]
struct LeaseRow {
    owner: Option<String>,
    epoch: Option<I64>,
    expires_at: Option<Datetime>,
    heartbeat_at: Option<Datetime>,
}

impl LeaseRow {
    fn into_lease(self, duty: &str) -> Lease {
        Lease {
            duty: duty.to_string(),
            owner: self.owner.unwrap_or_default(),
            epoch: self.epoch.map(I64::get).unwrap_or(0),
            expires_at: self.expires_at,
            heartbeat_at: self.heartbeat_at,
        }
    }
}

/// Creates the lease table and fields when absent (idempotent).
///
/// Call once per boot before [`acquire`]/[`heartbeat`]/[`release`]/[`read`]:
/// those helpers assume the table exists and do not re-run DDL on every poll.
pub async fn ensure_table(exec: &dyn Executor) -> Result<(), DbError> {
    for statement in DDL {
        exec.execute(statement).await?;
    }
    Ok(())
}

/// Record id for a duty: `runtime_lease:⟨schema⟩`.
///
/// A duty that already carries `:` (the `log_ingest:<source>` shape WQ-11 will
/// add) keeps its readable form inside a backtick-quoted key. The rendered id
/// must pass [`is_safe_record_id`] — it is the only interpolated identifier in
/// this module (every content-bearing value is bound).
pub fn record_id(duty: &str) -> Result<String, DbError> {
    let duty = duty.trim();
    if duty.is_empty() {
        return Err(invalid_duty(duty));
    }
    let id = if duty.contains(':') || duty.contains('⟨') || duty.contains('⟩') {
        format!("{TABLE}:`{duty}`")
    } else {
        format_record_id(TABLE, duty)
    };
    if !is_safe_record_id(&id) {
        return Err(invalid_duty(duty));
    }
    Ok(id)
}

fn invalid_duty(duty: &str) -> DbError {
    DbError::Query {
        message: format!(
            "invalid runtime lease duty {duty:?}: duties must be non-empty, carry no quotes, \
             backticks, whitespace or statement separators"
        ),
        duration_ms: 0,
    }
}

/// Acquires `duty` for `owner` (or renews it when already held by `owner`).
///
/// `Ok(None)` means a live lease is held by another owner; it never errors for
/// contention. The returned epoch is the fencing token every later heartbeat,
/// release and duty write must present.
pub async fn acquire(
    exec: &dyn Executor,
    duty: &str,
    owner: &str,
    lease_secs: u64,
) -> Result<Option<Lease>, DbError> {
    let owner = owner.trim();
    if owner.is_empty() {
        return Err(DbError::Query {
            message: "runtime lease owner must not be empty".to_string(),
            duration_ms: 0,
        });
    }
    let id = record_id(duty)?;

    // 1. Fast path: the record exists and is free (expired / never held) or
    //    already ours. A missing record updates zero rows without erroring.
    if let Some(lease) = update_acquire(exec, &id, duty, owner, lease_secs).await? {
        return Ok(Some(lease));
    }

    // 2. Zero rows: either the record is absent (create it) or a live lease is
    //    held by another owner (not acquired).
    if read(exec, duty).await?.is_some() {
        return Ok(None);
    }

    // 3. Fresh record. A concurrent creator makes CREATE fail; the retry
    //    UPDATE then either wins the now-existing record or reports it held.
    //    The retry is decided by rows, never by the error message.
    match create_lease(exec, &id, duty, owner, lease_secs).await {
        Ok(Some(lease)) => Ok(Some(lease)),
        Ok(None) => Ok(None),
        Err(create_err) => match update_acquire(exec, &id, duty, owner, lease_secs).await {
            Ok(Some(lease)) => Ok(Some(lease)),
            Ok(None) => Ok(None),
            Err(_) => Err(create_err),
        },
    }
}

/// Renews `duty` for `owner` at `epoch`. `false` = zero rows matched, i.e. the
/// lease was lost (expired and taken over, or a stale epoch).
pub async fn heartbeat(
    exec: &dyn Executor,
    duty: &str,
    owner: &str,
    epoch: i64,
    lease_secs: u64,
) -> Result<bool, DbError> {
    let id = record_id(duty)?;
    let sql = format!(
        "UPDATE {id} SET expires_at = time::now() + {lease_secs}s, \
         heartbeat_at = time::now() \
         WHERE owner = $owner AND epoch = $epoch RETURN AFTER;"
    );
    let mut vars = Vars::new();
    vars.insert("owner".into(), Value::from_t(owner));
    vars.insert("epoch".into(), Value::from_t(epoch));
    let outcome = exec.smart_query(&sql, vars).await?;
    Ok(!outcome.rows::<LeaseRow>(&sql)?.is_empty())
}

/// Releases `duty`: `expires_at = time::now()` so the next acquisition is
/// immediate. Fenced by `owner` + `epoch`; `false` = zero rows matched (the
/// lease was already lost — releasing is then a no-op, never a steal).
pub async fn release(
    exec: &dyn Executor,
    duty: &str,
    owner: &str,
    epoch: i64,
) -> Result<bool, DbError> {
    let id = record_id(duty)?;
    let sql = format!(
        "UPDATE {id} SET expires_at = time::now() \
         WHERE owner = $owner AND epoch = $epoch RETURN AFTER;"
    );
    let mut vars = Vars::new();
    vars.insert("owner".into(), Value::from_t(owner));
    vars.insert("epoch".into(), Value::from_t(epoch));
    let outcome = exec.smart_query(&sql, vars).await?;
    Ok(!outcome.rows::<LeaseRow>(&sql)?.is_empty())
}

/// Reads the lease record, if any (observability and tests). Pure read: the
/// table must exist ([`ensure_table`]).
pub async fn read(exec: &dyn Executor, duty: &str) -> Result<Option<Lease>, DbError> {
    let id = record_id(duty)?;
    let sql = format!("SELECT owner, epoch, expires_at, heartbeat_at FROM {id};");
    let outcome = exec.execute(&sql).await?;
    first_lease(duty, &outcome, &sql)
}

/// Lists every lease row (observability, `runtime status`). Pure read: the
/// table must exist ([`ensure_table`]).
pub async fn list(exec: &dyn Executor) -> Result<Vec<Lease>, DbError> {
    let sql =
        format!("SELECT id, owner, epoch, expires_at, heartbeat_at FROM {TABLE} ORDER BY id;");
    let rows: Vec<LeaseListRow> = exec.smart_query(&sql, Vars::new()).await?.rows(&sql)?;
    Ok(rows.into_iter().map(LeaseListRow::into_lease).collect())
}

/// `list` row: the record id carries the duty key.
#[derive(Debug, SurrealValue)]
struct LeaseListRow {
    id: RecordId,
    owner: Option<String>,
    epoch: Option<I64>,
    expires_at: Option<Datetime>,
    heartbeat_at: Option<Datetime>,
}

impl LeaseListRow {
    fn into_lease(self) -> Lease {
        let duty = match &self.id.key {
            RecordIdKey::String(key) => key.clone(),
            _ => crate::ids::format_record(&self.id),
        };
        Lease {
            duty,
            owner: self.owner.unwrap_or_default(),
            epoch: self.epoch.map(I64::get).unwrap_or(0),
            expires_at: self.expires_at,
            heartbeat_at: self.heartbeat_at,
        }
    }
}

async fn update_acquire(
    exec: &dyn Executor,
    id: &str,
    duty: &str,
    owner: &str,
    lease_secs: u64,
) -> Result<Option<Lease>, DbError> {
    let sql = format!(
        "UPDATE {id} SET owner = $owner, epoch = epoch + 1, \
         expires_at = time::now() + {lease_secs}s, heartbeat_at = time::now(), \
         metadata = $metadata \
         WHERE expires_at = NONE OR expires_at < time::now() OR owner = $owner \
         RETURN AFTER;"
    );
    let mut vars = Vars::new();
    vars.insert("owner".into(), Value::from_t(owner));
    vars.insert("metadata".into(), lease_metadata());
    let outcome = exec.smart_query(&sql, vars).await?;
    first_lease(duty, &outcome, &sql)
}

async fn create_lease(
    exec: &dyn Executor,
    id: &str,
    duty: &str,
    owner: &str,
    lease_secs: u64,
) -> Result<Option<Lease>, DbError> {
    let sql = format!(
        "CREATE {id} SET owner = $owner, epoch = 0, \
         expires_at = time::now() + {lease_secs}s, heartbeat_at = time::now(), \
         metadata = $metadata RETURN AFTER;"
    );
    let mut vars = Vars::new();
    vars.insert("owner".into(), Value::from_t(owner));
    vars.insert("metadata".into(), lease_metadata());
    let outcome = exec.smart_query(&sql, vars).await?;
    first_lease(duty, &outcome, &sql)
}

/// `{version, pid}` — who holds the lease, for `runtime status` (T2.4).
fn lease_metadata() -> Value {
    let mut metadata = Object::new();
    metadata.insert(
        "version".to_string(),
        Value::from_t(env!("CARGO_PKG_VERSION")),
    );
    metadata.insert(
        "pid".to_string(),
        Value::from_t(i64::from(std::process::id())),
    );
    Value::Object(metadata)
}

fn first_lease(
    duty: &str,
    outcome: &crate::executor::QueryOutcome,
    sql: &str,
) -> Result<Option<Lease>, DbError> {
    let rows: Vec<LeaseRow> = outcome.rows(sql)?;
    Ok(rows.into_iter().next().map(|row| row.into_lease(duty)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_id_formats_the_schema_duty() {
        assert_eq!(
            record_id(SCHEMA_DUTY).expect("schema duty"),
            "runtime_lease:⟨schema⟩"
        );
    }

    /// WQ-11 will use `log_ingest:<source>` duties: the colon stays inside the
    /// record key, never in the table position.
    #[test]
    fn record_id_keeps_colon_duties_in_the_key() {
        let id = record_id("log_ingest:app").expect("duty with a source");
        assert_eq!(id, "runtime_lease:`log_ingest:app`");
        assert!(id.starts_with("runtime_lease:"), "{id}");
    }

    #[test]
    fn record_id_rejects_unsafe_duties() {
        for duty in ["", "  ", "a b", "x; DROP TABLE runtime_lease", "a'b", "a`b"] {
            assert!(record_id(duty).is_err(), "duty {duty:?} must be rejected");
        }
    }

    #[tokio::test]
    async fn acquire_rejects_an_empty_owner() {
        // Validation happens before any query: a fake executor that panics on
        // use proves no statement is sent.
        struct NeverUsed;
        #[async_trait::async_trait]
        impl Executor for NeverUsed {
            async fn execute(&self, _sql: &str) -> Result<crate::executor::QueryOutcome, DbError> {
                panic!("no statement may run for an invalid owner");
            }
            async fn smart_query(
                &self,
                _sql: &str,
                _vars: Vars,
            ) -> Result<crate::executor::QueryOutcome, DbError> {
                panic!("no statement may run for an invalid owner");
            }
        }
        let err = acquire(&NeverUsed, SCHEMA_DUTY, " ", 30)
            .await
            .expect_err("empty owner");
        assert!(err.to_string().contains("owner must not be empty"), "{err}");
    }
}
