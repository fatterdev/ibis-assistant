//! WQ-10 T2.1 — `runtime`: the peer registry of a shared topology.
//!
//! One record per process boot (`runtime:⟨host_pid_uuid⟩`), SCHEMAFULL per
//! spec §3.3. The table is **additive and opt-in**: it is only created when a
//! caller enables runtime leases (`runtime.leases.enabled=true`); the embedded
//! default never issues this DDL, so today's behavior is unchanged.
//!
//! Every time comes from the database (`time::now()`): `started_at` is the
//! boot time, `last_seen` the liveness signal. The record id is derived from
//! the same `host:pid:uuid8` owner string the lease module fences on, so a
//! peer and its duties are linked by `owner` without a second identity scheme.
//!
//! `runtime_lease` (T1.2, [`crate::lease`]) remains the coarse mutual
//! exclusion primitive; this module only records who is alive and which
//! roles/capabilities it advertises. T2.2 gates the workers on the duties;
//! T2.4 exposes the peer list in `runtime status`.

use crate::error::DbError;
use crate::executor::{Executor, Vars};
use crate::ids::{format_record_id, is_safe_record_id, sanitize_id};
use crate::lease;
use crate::tables::RuntimePeerRow;
use crate::value::{Datetime, Value};

/// The peer table (one record per process boot).
pub const TABLE: &str = "runtime";

/// `runtime` DDL (spec §3.3). Additive and idempotent: safe to re-run on every
/// boot and harmless on stores that never enable leases.
pub const DDL: &[&str] = &[
    "DEFINE TABLE IF NOT EXISTS runtime SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS host ON TABLE runtime TYPE string;",
    "DEFINE FIELD IF NOT EXISTS pid ON TABLE runtime TYPE int;",
    "DEFINE FIELD IF NOT EXISTS version ON TABLE runtime TYPE string;",
    "DEFINE FIELD IF NOT EXISTS roles ON TABLE runtime TYPE array<string> DEFAULT [];",
    "DEFINE FIELD IF NOT EXISTS capabilities ON TABLE runtime TYPE array<string> DEFAULT [];",
    "DEFINE FIELD IF NOT EXISTS started_at ON TABLE runtime TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS last_seen ON TABLE runtime TYPE datetime DEFAULT time::now();",
    // Additive lookup index for `list` / `prune_stale` (not part of the sketch).
    "DEFINE INDEX IF NOT EXISTS runtime_last_seen ON TABLE runtime COLUMNS last_seen;",
];

/// The six worker duty names (same vocabulary as `runtime.worker.duties`).
pub const CONSOLIDATION_DUTY: &str = "consolidation";
pub const NOTIFICATIONS_DUTY: &str = "notifications";
pub const POLLING_DUTY: &str = "polling";
pub const BATCH_DUTY: &str = "batch";
pub const INDEXING_DUTY: &str = "indexing";
/// WQ-14: the product telemetry collector (light, non-heavy).
pub const HEALTH_DUTY: &str = "health";
/// The schema/migration duty (owned by T1.2's bootstrap).
pub const SCHEMA_DUTY: &str = lease::SCHEMA_DUTY;

/// The six worker duties in the config's default order.
pub const WORKER_DUTIES: [&str; 6] = [
    CONSOLIDATION_DUTY,
    NOTIFICATIONS_DUTY,
    POLLING_DUTY,
    BATCH_DUTY,
    INDEXING_DUTY,
    HEALTH_DUTY,
];

/// One registered runtime peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePeer {
    /// `runtime:⟨…⟩` record id.
    pub id: String,
    pub host: String,
    pub pid: i64,
    pub version: String,
    pub roles: Vec<String>,
    pub capabilities: Vec<String>,
    pub started_at: Option<Datetime>,
    pub last_seen: Option<Datetime>,
}

impl RuntimePeer {
    fn from_row(row: RuntimePeerRow) -> Self {
        RuntimePeer {
            id: crate::ids::format_record(&row.id),
            host: row.host.unwrap_or_default(),
            pid: row.pid.map(|pid| pid.get()).unwrap_or(0),
            version: row.version.unwrap_or_default(),
            roles: row.roles.unwrap_or_default(),
            capabilities: row.capabilities.unwrap_or_default(),
            started_at: row.started_at,
            last_seen: row.last_seen,
        }
    }
}

/// Inputs for [`register`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeRegistration {
    /// `host:pid:uuid8` owner (same value as the lease owner).
    pub owner: String,
    pub host: String,
    pub pid: i64,
    pub version: String,
    pub roles: Vec<String>,
    pub capabilities: Vec<String>,
}

impl RuntimeRegistration {
    /// Builds a registration from the process identity and its advertised
    /// roles/capabilities. Unknown/blank names are trimmed and de-duplicated;
    /// the caller owns the vocabulary (config resolution happens earlier).
    pub fn new(
        owner: impl Into<String>,
        host: impl Into<String>,
        pid: i64,
        version: impl Into<String>,
        roles: Vec<String>,
        capabilities: Vec<String>,
    ) -> Self {
        RuntimeRegistration {
            owner: owner.into(),
            host: host.into(),
            pid,
            version: version.into(),
            roles: normalize_names(roles),
            capabilities: normalize_names(capabilities),
        }
    }
}

fn normalize_names(values: Vec<String>) -> Vec<String> {
    let mut names = Vec::new();
    for value in values {
        let name = value.trim().to_string();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Record id for a peer: `runtime:⟨sanitize(owner)⟩`.
///
/// The owner already carries the boot-unique `host:pid:uuid8`; sanitizing it
/// keeps the readable host and pid while the uuid prevents two boots on the
/// same host/pid from sharing a row.
pub fn peer_id(owner: &str) -> Result<String, DbError> {
    let owner = owner.trim();
    if owner.is_empty()
        || owner.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || matches!(character, ';' | '\'' | '"' | '`' | '\\')
        })
    {
        return Err(invalid_owner(owner));
    }
    let id = format_record_id(TABLE, &sanitize_id(owner));
    if !is_safe_record_id(&id) {
        return Err(invalid_owner(owner));
    }
    Ok(id)
}

fn invalid_owner(owner: &str) -> DbError {
    DbError::Query {
        message: format!(
            "invalid runtime owner {owner:?}: owners must be non-empty and carry no \
             quotes, backticks, whitespace or statement separators"
        ),
        duration_ms: 0,
    }
}

/// The process owner id shared by the lease and the peer registry:
/// `host:pid:uuid8`. The uuid is fixed once per process (a restart is a new
/// peer), so the schema lease, the peer row and every duty lease carry the
/// same owner — `runtime status` relies on that link.
pub fn owner_id() -> String {
    static OWNER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    OWNER
        .get_or_init(|| {
            let host = std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "unknown".to_string());
            let uuid = uuid::Uuid::new_v4().simple().to_string();
            format!("{host}:{}:{}", std::process::id(), &uuid[..8])
        })
        .clone()
}

/// Creates the peer table and fields when absent (idempotent).
pub async fn ensure_table(exec: &dyn Executor) -> Result<(), DbError> {
    for statement in DDL {
        exec.execute(statement).await?;
    }
    Ok(())
}

/// Registers (or re-registers) this process. `started_at` is set once by the
/// DDL default; a re-registration only refreshes `last_seen`.
pub async fn register(
    exec: &dyn Executor,
    registration: &RuntimeRegistration,
) -> Result<RuntimePeer, DbError> {
    let id = peer_id(&registration.owner)?;
    if registration.host.trim().is_empty() {
        return Err(DbError::Query {
            message: "runtime registration: host must not be empty".to_string(),
            duration_ms: 0,
        });
    }
    if registration.version.trim().is_empty() {
        return Err(DbError::Query {
            message: "runtime registration: version must not be empty".to_string(),
            duration_ms: 0,
        });
    }
    if registration.pid < 0 {
        return Err(DbError::Query {
            message: "runtime registration: pid must not be negative".to_string(),
            duration_ms: 0,
        });
    }

    let sql = format!(
        "UPSERT {id} SET host = $host, pid = $pid, version = $version, \
         roles = $roles, capabilities = $capabilities, last_seen = time::now() \
         RETURN AFTER;"
    );
    let mut vars = Vars::new();
    vars.insert("host".into(), Value::from_t(registration.host.trim()));
    vars.insert("pid".into(), Value::from_t(registration.pid));
    vars.insert("version".into(), Value::from_t(registration.version.trim()));
    vars.insert(
        "roles".into(),
        Value::from_t(
            registration
                .roles
                .iter()
                .map(|role| Value::from_t(role.as_str()))
                .collect::<Vec<Value>>(),
        ),
    );
    vars.insert(
        "capabilities".into(),
        Value::from_t(
            registration
                .capabilities
                .iter()
                .map(|capability| Value::from_t(capability.as_str()))
                .collect::<Vec<Value>>(),
        ),
    );
    let outcome = exec.smart_query(&sql, vars).await?;
    let rows: Vec<RuntimePeerRow> = outcome.rows(&sql)?;
    rows.into_iter()
        .next()
        .map(RuntimePeer::from_row)
        .ok_or_else(|| DbError::Query {
            message: format!("runtime registration for {id} returned no row"),
            duration_ms: 0,
        })
}

/// Refreshes `last_seen`. `false` = the peer row is gone (pruned or removed),
/// which a runtime should treat as "re-register before advertising duties".
pub async fn heartbeat(exec: &dyn Executor, id: &str) -> Result<bool, DbError> {
    validate_peer_id(id)?;
    let sql = format!("UPDATE {id} SET last_seen = time::now() RETURN AFTER;");
    let outcome = exec.smart_query(&sql, Vars::new()).await?;
    Ok(!outcome.rows::<RuntimePeerRow>(&sql)?.is_empty())
}

/// Removes the peer on a graceful stop. `false` = already absent (pruned or a
/// previous stop); never an error.
pub async fn deregister(exec: &dyn Executor, id: &str) -> Result<bool, DbError> {
    validate_peer_id(id)?;
    let sql = format!("DELETE {id} RETURN BEFORE;");
    let outcome = exec.smart_query(&sql, Vars::new()).await?;
    Ok(!outcome.rows::<RuntimePeerRow>(&sql)?.is_empty())
}

/// Reads one peer; `None` when absent.
pub async fn read(exec: &dyn Executor, id: &str) -> Result<Option<RuntimePeer>, DbError> {
    validate_peer_id(id)?;
    let sql = format!("SELECT * FROM {id};");
    let rows: Vec<RuntimePeerRow> = exec.smart_query(&sql, Vars::new()).await?.rows(&sql)?;
    Ok(rows.into_iter().next().map(RuntimePeer::from_row))
}

/// Lists every registered peer, most recently seen first (T2.4 payload).
pub async fn list(exec: &dyn Executor) -> Result<Vec<RuntimePeer>, DbError> {
    let sql = format!("SELECT * FROM {TABLE} ORDER BY last_seen DESC;");
    let rows: Vec<RuntimePeerRow> = exec.smart_query(&sql, Vars::new()).await?.rows(&sql)?;
    Ok(rows.into_iter().map(RuntimePeer::from_row).collect())
}

/// Deletes peers whose `last_seen` is older than `stale_secs` (a crashed
/// process never deregisters). Returns the number of rows removed.
pub async fn prune_stale(exec: &dyn Executor, stale_secs: u64) -> Result<usize, DbError> {
    if stale_secs == 0 {
        return Err(DbError::Query {
            message: "runtime prune: stale_secs must be greater than zero".to_string(),
            duration_ms: 0,
        });
    }
    let sql =
        format!("DELETE {TABLE} WHERE last_seen < time::now() - {stale_secs}s RETURN BEFORE;");
    let outcome = exec.smart_query(&sql, Vars::new()).await?;
    Ok(outcome.rows::<RuntimePeerRow>(&sql)?.len())
}

/// `log_ingest:<source>` duty for WQ-11 (single writer per source).
pub fn log_ingest_duty(source: &str) -> Result<String, DbError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(DbError::Query {
            message: "log_ingest duty: source must not be empty".to_string(),
            duration_ms: 0,
        });
    }
    let duty = format!("log_ingest:{source}");
    // Reuses the lease validator: the rendered id must be safe to interpolate.
    lease::record_id(&duty)?;
    Ok(duty)
}

fn validate_peer_id(id: &str) -> Result<(), DbError> {
    if !is_safe_record_id(id) || !id.starts_with(&format!("{TABLE}:")) {
        return Err(DbError::Query {
            message: format!("invalid runtime peer id {id:?}"),
            duration_ms: 0,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_id_keeps_the_boot_identity_readable() {
        let id = peer_id("host:1234:abcd1234").expect("peer id");
        assert_eq!(id, "runtime:⟨host_1234_abcd1234⟩");
        assert!(id.starts_with("runtime:"));
        assert!(is_safe_record_id(&id));
    }

    #[test]
    fn peer_id_rejects_empty_and_unsafe_owners() {
        for owner in ["", "  ", ";", "a; DROP TABLE runtime", "a b", "a'b", "a`b"] {
            assert!(peer_id(owner).is_err(), "owner {owner:?} must be rejected");
        }
    }

    #[test]
    fn owner_id_is_process_unique_and_namespaced() {
        let first = owner_id();
        let second = owner_id();
        assert_eq!(first, second, "one owner id per process boot");
        assert!(first.contains(&std::process::id().to_string()));
        assert_eq!(first.split(':').count(), 3, "host:pid:uuid8 shape: {first}");
    }

    #[test]
    fn worker_duty_vocabulary_is_frozen() {
        assert_eq!(
            WORKER_DUTIES,
            [
                "consolidation",
                "notifications",
                "polling",
                "batch",
                "indexing",
                "health"
            ]
        );
        assert_eq!(SCHEMA_DUTY, "schema");
    }

    #[test]
    fn log_ingest_duty_uses_the_lease_key_form() {
        assert_eq!(log_ingest_duty("app").expect("duty"), "log_ingest:app");
        assert_eq!(
            lease::record_id(&log_ingest_duty("orders.log").expect("duty")).expect("id"),
            "runtime_lease:`log_ingest:orders.log`"
        );
        assert!(log_ingest_duty("  ").is_err());
        assert!(log_ingest_duty("a;b").is_err());
    }

    #[test]
    fn registration_normalizes_names() {
        let registration = RuntimeRegistration::new(
            "host:1:abc",
            "host",
            1,
            "0.2.0",
            vec![" worker ".into(), "worker".into(), "".into(), "mcp".into()],
            vec![" ingest ".into()],
        );
        assert_eq!(registration.roles, vec!["worker", "mcp"]);
        assert_eq!(registration.capabilities, vec!["ingest"]);
    }
}
