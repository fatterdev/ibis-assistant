//! Migration framework.
//!
//! Everything is born fresh — the final-state DDL ships with migrations 1–5
//! folded into [`crate::schema`], so this framework starts its real history
//! at **WQ-9 migration 1** (memory dynamics backfill) and continues with
//! **WQ-8 migration 2** (native `cancelled` task status + `cancel_requested`).
//! What is implemented and unit-tested is the framework behavior itself:
//! - the version record `migration:current` (table `migration`, schemaless);
//! - **UPSERT-only persistence**: `UPSERT migration:current SET version = $version,
//!   applied_at = time::now;` — `UPSERT` creates the record on a fresh database
//!   where `UPDATE` cannot;
//! - pending migrations apply in ascending id order regardless of input order,
//!   duplicate ids are rejected (F13), each followed immediately by its
//!   version record write;
//! - already-applied versions are skipped.

use std::cmp::Ordering;

use crate::error::DbError;
use crate::executor::{vars, Executor, Vars};
use crate::value::{SurrealValue, Value, I64};

/// One migration: a monotonically increasing version and its SurrealQL.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub id: i64,
    pub sql: &'static str,
}

/// Migration history. WQ-9 opens it with id 1 (the dynamics backfill over the
/// final-state DDL, which already declares every field and carries its own
/// `MIGRATE EXISTING ROWS`); WQ-8 R6/A5 adds id 2 (the native `cancelled`
/// task status and the `cancel_requested` fence flag).
///
/// The backfill is data-only and guarded by the current values, so a manual
/// re-run is harmless: `memory_tier = 'medium'` only flips rows still on the
/// DDL default, `pinned = false` only flips rule/constraint rows, and
/// `decay_rate = 0.02` only rewrites rows still on the default rate.
/// Memories created after this migration keep the DDL defaults (`medium`,
/// `0.02`) until the T4.1 tier/promotion writer assigns them.
///
/// Boot order matters: [`crate::schema::init_schema`] runs first (it declares
/// the fields these migrations update), then `migrate`.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        id: 1,
        sql: concat!(
            "UPDATE memory SET memory_tier = 'fast' WHERE kind = 'observation' AND memory_tier = 'medium';\n",
            "UPDATE memory SET memory_tier = 'slow' WHERE kind IN ['rule', 'constraint'] AND memory_tier = 'medium';\n",
            "UPDATE memory SET pinned = true WHERE kind IN ['rule', 'constraint'] AND pinned = false;\n",
            "UPDATE memory SET decay_rate = 0.10 WHERE memory_tier = 'fast' AND decay_rate = 0.02;\n",
            "UPDATE memory SET decay_rate = 0.002 WHERE memory_tier = 'slow' AND decay_rate = 0.02;",
        ),
    },
    // WQ-8 R6 + A5: `cancelled` becomes a native `task_status` value and the
    // task table gains the durable `cancel_requested` fence flag.
    //
    // Live-probed on SurrealDB 4.0.0 (ws://127.0.0.1:38000): a bare
    // `DEFINE TYPE OVERWRITE task_status …` is rejected while any field names
    // the type ("Cannot change the values of the type 'task_status': the field
    // 'status' on the table 'task' has a type that names it"), and
    // `REMOVE FIELD status` is rejected while an index reads it ("the index
    // `task_status_kind` reads its values, which the removal clears: remove the
    // index first"). `REMOVE FIELD` also drops the column's values, so the
    // live statuses are staged and restored around the type overwrite. The
    // statements are guarded (`status_migrating = NONE`, `status = NONE`) so a
    // re-run after a partial failure never clobbers the staged values, and the
    // whole sequence was re-run twice on a populated probe table with the
    // statuses intact.
    Migration {
        id: 2,
        sql: concat!(
            // A5: the flag on pre-existing rows (idempotent; the DDL declares
            // the same field for new stores).
            "DEFINE FIELD IF NOT EXISTS cancel_requested ON TABLE task TYPE bool DEFAULT false MIGRATE EXISTING ROWS AS task_cancel_requested_v1 USING false FALLBACK false;\n",
            // 1. Stage the live statuses: `REMOVE FIELD` wipes the column.
            "DEFINE FIELD IF NOT EXISTS status_migrating ON TABLE task TYPE option<string>;\n",
            "UPDATE task SET status_migrating = status WHERE status_migrating = NONE AND status != NONE;\n",
            // 2. Detach every reader of the named type, then extend it.
            "REMOVE INDEX IF EXISTS task_status_kind ON TABLE task;\n",
            "REMOVE FIELD IF EXISTS status ON TABLE task;\n",
            "DEFINE TYPE OVERWRITE task_status AS 'queued' | 'running' | 'completed' | 'cancelled' | 'failed';\n",
            // 3. Restore the field, its index and the staged values.
            "DEFINE FIELD IF NOT EXISTS status ON TABLE task TYPE task_status DEFAULT 'queued';\n",
            "DEFINE INDEX IF NOT EXISTS task_status_kind ON TABLE task COLUMNS status, kind;\n",
            "UPDATE task SET status = status_migrating WHERE status = NONE AND status_migrating != NONE;\n",
            "REMOVE FIELD IF EXISTS status_migrating ON TABLE task;",
        ),
    },
];

/// The version record (the only row of the `migration` table).
pub const CURRENT_RECORD: &str = "migration:current";

/// WQ-10 T1.2: the minimum-client-version record. Schemaless like
/// [`CURRENT_RECORD`], additive, and absent until a leased owner records it —
/// a store bootstrapped with `runtime.leases.enabled=false` never carries it.
pub const MIN_CLIENT_VERSION_RECORD: &str = "migration:min_client_version";

const DEFINE_MIGRATION_TABLE: &str = "DEFINE TABLE IF NOT EXISTS migration SCHEMALESS;";
const SELECT_CURRENT: &str = "SELECT version FROM migration:current;";
const UPSERT_CURRENT: &str =
    "UPSERT migration:current SET version = $version, applied_at = time::now();";
const SELECT_MIN_CLIENT: &str = "SELECT version FROM migration:min_client_version;";
const UPSERT_MIN_CLIENT: &str =
    "UPSERT migration:min_client_version SET version = $version, recorded_at = time::now();";

/// Highest migration id in the shipped history (0 when the history is empty).
pub fn latest_version() -> i64 {
    MIGRATIONS.iter().map(|m| m.id).max().unwrap_or(0)
}

/// Creates the schemaless `migration` table when absent (idempotent).
///
/// The leased bootstrap calls this before its first read: the reader path
/// verifies `migration:current`/`min_client_version` while the owner may not
/// have run [`migrate`] yet, and SurrealDB 4.0 errors on a `SELECT` from a
/// missing table. The statement is the same one [`migrate_with`] issues first.
pub async fn ensure_migration_table(exec: &dyn Executor) -> Result<(), DbError> {
    exec.execute(DEFINE_MIGRATION_TABLE).await?;
    Ok(())
}

/// Applies all pending migrations from the built-in history ([`MIGRATIONS`]).
pub async fn migrate(exec: &dyn Executor) -> Result<i64, DbError> {
    migrate_with(exec, MIGRATIONS).await
}

/// Framework entry point over an explicit migration list (unit-test seam).
///
/// The list is applied **deterministically**: migrations are sorted by id
/// ascending and duplicate ids are rejected (F13 — an unsorted `[3, 2]` list
/// used to end at version 2 and re-apply 3 on the next boot). The version
/// record is persisted only after each migration succeeds, so a failing
/// migration never advances the version.
pub async fn migrate_with(exec: &dyn Executor, migrations: &[Migration]) -> Result<i64, DbError> {
    tracing::info!("Checking for database migrations...");
    ensure_migration_table(exec).await?;

    let mut sorted: Vec<&Migration> = migrations.iter().collect();
    sorted.sort_by_key(|m| m.id);
    if let Some(dup) = sorted.windows(2).find(|w| w[0].id == w[1].id) {
        return Err(DbError::Decode {
            message: format!("duplicate migration id {}", dup[0].id),
        });
    }

    let current = current_version(exec).await?;
    tracing::info!("Current DB version: {current}");

    let mut version = current;
    for migration in sorted.iter().filter(|m| m.id > current) {
        tracing::info!("Applying migration {}...", migration.id);
        exec.execute(migration.sql).await?;
        record_version(exec, migration.id).await?;
        version = migration.id;
    }
    Ok(version)
}

/// Reads the persisted version. A missing `migration:current` record (fresh DB)
/// reads as version 0; query failures are propagated ( swallowed all errors
/// here, which could silently replay migrations — fixed in this crate).
pub async fn current_version(exec: &dyn Executor) -> Result<i64, DbError> {
    let outcome = exec.execute(SELECT_CURRENT).await?;
    let Some(Value::Array(rows)) = outcome.first() else {
        return Ok(0);
    };
    for row in rows {
        let Value::Object(map) = row else {
            continue;
        };
        let Some(v) = map.get("version") else {
            continue;
        };
        let n: surrealdb::types::Number = v.clone().into_t().map_err(|e| DbError::Decode {
            message: format!("migration:current.version: {e}"),
        })?;
        if let Some(version) = n.to_int() {
            return Ok(version);
        }
    }
    Ok(0)
}

/// Persists the applied version. UPSERT-only: the
/// statement must create `migration:current` on a fresh database, which plain
/// `UPDATE` cannot; `CREATE` would fail once the record exists.
pub async fn record_version(exec: &dyn Executor, version: i64) -> Result<(), DbError> {
    let v: Vars = vars([("version", I64(version))]);
    exec.smart_query(UPSERT_CURRENT, v).await?;
    Ok(())
}

/// Row projection for the `migration:min_client_version` record.
#[derive(Debug, SurrealValue)]
struct MinClientVersionRow {
    version: Option<String>,
}

/// Reads the recorded minimum client version, if any.
///
/// Pure read; the `migration` table must exist ([`ensure_migration_table`] or
/// [`migrate`]). `None` means no gate was ever recorded — a store bootstrapped
/// with leases disabled, or an owner that has not finished yet.
pub async fn read_min_client_version(exec: &dyn Executor) -> Result<Option<String>, DbError> {
    let outcome = exec.execute(SELECT_MIN_CLIENT).await?;
    let rows: Vec<MinClientVersionRow> = outcome.rows(SELECT_MIN_CLIENT)?;
    Ok(rows
        .into_iter()
        .find_map(|row| row.version.filter(|version| !version.trim().is_empty())))
}

/// Records (raises) the minimum client version. Never lowers it: an older
/// owner that slipped past an unparseable gate cannot relax a newer schema's
/// requirement. The schema lease serializes owners, so the read-then-write is
/// safe under the T1.2 contract.
pub async fn record_min_client_version(exec: &dyn Executor, version: &str) -> Result<(), DbError> {
    let version = version.trim();
    if version.is_empty() {
        return Err(DbError::Decode {
            message: "min_client_version: empty version".to_string(),
        });
    }
    if let Some(existing) = read_min_client_version(exec).await? {
        if compare_versions(version, &existing) == Some(Ordering::Less) {
            tracing::warn!(
                "min_client_version: refusing to lower the recorded {existing} to {version}"
            );
            return Ok(());
        }
    }
    exec.smart_query(UPSERT_MIN_CLIENT, vars([("version", version)]))
        .await?;
    Ok(())
}

/// WQ-10 T1.2 version gate: refuses a client older than the recorded minimum.
///
/// Returns the recorded minimum (`None` when no gate exists). An unparseable
/// version on either side is **not** a gate — it warns and lets the client
/// through, because guessing would lock users out of their own store.
pub async fn check_min_client_version(
    exec: &dyn Executor,
    client_version: &str,
) -> Result<Option<String>, DbError> {
    let Some(min) = read_min_client_version(exec).await? else {
        return Ok(None);
    };
    match compare_versions(client_version, &min) {
        Some(Ordering::Less) => Err(DbError::ClientVersionTooOld {
            client: client_version.to_string(),
            min,
        }),
        Some(_) => Ok(Some(min)),
        None => {
            tracing::warn!(
                "min_client_version: cannot compare client {client_version:?} with the recorded \
                 minimum {min:?}; version gate skipped"
            );
            Ok(Some(min))
        }
    }
}

/// Numeric, dot-separated version comparison (client vs minimum).
///
/// Tolerant of pre-release/build suffixes (`0.2.0-rc1`, `0.2.0+build.7`):
/// everything from the first `-`/`+` is ignored. Every remaining dot part must
/// be all digits; trailing zero parts are insignificant (`1.0` == `1.0.0`).
/// `None` = unparseable, which the gate treats as "do not enforce".
pub fn compare_versions(left: &str, right: &str) -> Option<Ordering> {
    Some(parse_version(left)?.cmp(&parse_version(right)?))
}

fn parse_version(version: &str) -> Option<Vec<u64>> {
    let core = version.trim();
    let core = core.split(['-', '+']).next().unwrap_or_default();
    if core.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for part in core.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(part.parse::<u64>().ok()?);
    }
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;
    use surrealdb::types::{Number, Object};

    struct RecordingExecutor {
        statements: Mutex<Vec<String>>,
        select_result: Option<Value>,
        /// Recorded `min_client_version` (the gate read).
        min_result: Option<Value>,
        /// SQL substring that makes `execute` fail (failure injection).
        fail_on: Option<String>,
        /// Versions bound by `UPSERT migration:current` writes.
        versions: Mutex<Vec<i64>>,
        /// Versions bound by `UPSERT migration:min_client_version` writes.
        min_versions: Mutex<Vec<String>>,
    }

    impl RecordingExecutor {
        fn new(select_result: Option<Value>) -> Self {
            RecordingExecutor {
                statements: Mutex::new(Vec::new()),
                select_result,
                min_result: None,
                fail_on: None,
                versions: Mutex::new(Vec::new()),
                min_versions: Mutex::new(Vec::new()),
            }
        }

        fn with_min(mut self, min: &str) -> Self {
            self.min_result = Some(min_version_result(min));
            self
        }

        fn statements(&self) -> Vec<String> {
            self.statements.lock().expect("recording executor").clone()
        }

        fn versions(&self) -> Vec<i64> {
            self.versions.lock().expect("recording executor").clone()
        }

        fn min_versions(&self) -> Vec<String> {
            self.min_versions
                .lock()
                .expect("recording executor")
                .clone()
        }
    }

    fn version_result(version: i64) -> Value {
        let mut obj = Object::new();
        obj.insert("version", Number::Int(version));
        Value::from_t(vec![Value::Object(obj)])
    }

    fn min_version_result(version: &str) -> Value {
        let mut obj = Object::new();
        obj.insert("version", Value::from_t(version));
        Value::from_t(vec![Value::Object(obj)])
    }

    #[async_trait]
    impl Executor for RecordingExecutor {
        async fn execute(&self, sql: &str) -> Result<QueryOutcome, DbError> {
            self.statements
                .lock()
                .expect("recording executor")
                .push(sql.to_string());
            if sql
                .trim()
                .starts_with("SELECT version FROM migration:current")
            {
                let result = self.select_result.clone().unwrap_or(Value::None);
                return Ok(QueryOutcome::Single(result));
            }
            if sql
                .trim()
                .starts_with("SELECT version FROM migration:min_client_version")
            {
                let result = self.min_result.clone().unwrap_or(Value::None);
                return Ok(QueryOutcome::Single(result));
            }
            if let Some(fail) = &self.fail_on {
                if sql.contains(fail.as_str()) {
                    return Err(DbError::Query {
                        message: format!("injected failure on {fail}"),
                        duration_ms: 0,
                    });
                }
            }
            Ok(QueryOutcome::Single(Value::None))
        }

        async fn smart_query(&self, sql: &str, v: Vars) -> Result<QueryOutcome, DbError> {
            if sql.contains("UPSERT migration:current") {
                if let Some(version) = v.get("version").and_then(|val| match val {
                    Value::Number(n) => n.to_int(),
                    _ => None,
                }) {
                    self.versions
                        .lock()
                        .expect("recording executor")
                        .push(version);
                }
            }
            if sql.contains("UPSERT migration:min_client_version") {
                if let Some(version) = v.get("version").and_then(|val| match val {
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                }) {
                    self.min_versions
                        .lock()
                        .expect("recording executor")
                        .push(version);
                }
            }
            self.execute(sql).await
        }
    }

    use crate::executor::QueryOutcome;

    const MEMORY_BACKFILL: Migration = Migration {
        id: 3,
        sql: "UPDATE memory SET kind = 'fact', status = 'current', visibility = 'team', confidence = 0.7, created_at = time::now(), updated_at = time::now() WHERE kind = NONE;",
    };

    /// F13: an unsorted `[3, 2]` list applies 2 then 3 and ends at version 3.
    #[tokio::test]
    async fn unsorted_migrations_apply_in_id_order() {
        let exec = RecordingExecutor::new(None);
        let earlier = Migration {
            id: 2,
            sql: "DEFINE TABLE _probe_m2 SCHEMALESS;",
        };
        let migrations = [MEMORY_BACKFILL, earlier];
        let version = migrate_with(&exec, &migrations).await.expect("migrate");
        assert_eq!(version, 3);
        let statements = exec.statements();
        let m2 = statements
            .iter()
            .position(|s| s.contains("_probe_m2"))
            .expect("migration 2 applied");
        let m3 = statements
            .iter()
            .position(|s| s.contains("kind = 'fact'"))
            .expect("migration 3 applied");
        assert!(m2 < m3, "migration 2 must run before 3: {statements:?}");
        assert_eq!(exec.versions(), vec![2, 3], "versions persist in order");
    }

    /// F13: duplicate ids are rejected instead of silently double-applied.
    #[tokio::test]
    async fn duplicate_migration_ids_are_rejected() {
        let exec = RecordingExecutor::new(None);
        let migrations = [MEMORY_BACKFILL, MEMORY_BACKFILL];
        let err = migrate_with(&exec, &migrations)
            .await
            .expect_err("duplicate ids");
        assert!(
            err.to_string().contains("duplicate migration id 3"),
            "{err}"
        );
    }

    /// F13: a failing migration does not advance the persisted version; the
    /// retry applies it again and completes.
    #[tokio::test]
    async fn failed_migration_does_not_advance_version() {
        let mut exec = RecordingExecutor::new(None);
        exec.fail_on = Some("kind = 'fact'".to_string());
        let err = migrate_with(&exec, &[MEMORY_BACKFILL])
            .await
            .expect_err("injected failure");
        assert!(err.to_string().contains("injected failure"), "{err}");
        let statements = exec.statements();
        assert!(
            statements.iter().any(|s| s.contains("kind = 'fact'")),
            "the failing migration ran: {statements:?}"
        );
        assert!(
            exec.versions().is_empty(),
            "version must not advance past a failed migration: {:?}",
            exec.versions()
        );

        // Retry with the failure cleared: the migration applies and the
        // version lands on 3.
        exec.fail_on = None;
        let version = migrate_with(&exec, &[MEMORY_BACKFILL])
            .await
            .expect("retry");
        assert_eq!(version, 3);
        assert_eq!(exec.versions(), vec![3]);
    }

    #[tokio::test]
    async fn applies_pending_migration() {
        let exec = RecordingExecutor::new(Some(version_result(2)));
        let migrations = [MEMORY_BACKFILL];
        let version = migrate_with(&exec, &migrations).await.expect("migrate");
        assert_eq!(version, 3);

        let statements = exec.statements();
        assert!(
            statements
                .iter()
                .any(|s| s.contains("kind = 'fact'") && s.contains("WHERE kind = NONE")),
            "expected migration 3 to backfill legacy memory rows, statements: {statements:?}"
        );
    }

    #[tokio::test]
    async fn skips_already_applied() {
        let exec = RecordingExecutor::new(Some(version_result(3)));
        let migrations = [MEMORY_BACKFILL];
        let version = migrate_with(&exec, &migrations).await.expect("migrate");
        assert_eq!(version, 3);
        let statements = exec.statements();
        assert!(
            !statements.iter().any(|s| s.contains("kind = 'fact'")),
            "applied migration must be skipped, statements: {statements:?}"
        );
    }

    #[tokio::test]
    async fn persists_version_with_upsert_only() {
        let exec = RecordingExecutor::new(None);
        let migrations = [MEMORY_BACKFILL];
        migrate_with(&exec, &migrations).await.expect("migrate");

        for statement in exec.statements() {
            let trimmed = statement.trim_start();
            assert!(
                !trimmed.starts_with("UPDATE migration:current")
                    && !trimmed.starts_with("CREATE migration:current"),
                "expected UPSERT-only version persistence, got {statement:?}"
            );
        }
        let statements = exec.statements();
        assert!(
            statements.iter().any(|s| s
                .trim_start()
                .starts_with("UPSERT migration:current SET version")),
            "expected UPSERT migration:current, statements: {statements:?}"
        );
    }

    /// The shipped history carries the WQ-9 dynamics backfill (id 1) and the
    /// WQ-8 R6/A5 task-status migration (id 2). Both apply once, in order, and
    /// a re-run at the head version is a no-op.
    #[tokio::test]
    async fn shipped_history_applies_both_migrations_once() {
        let exec = RecordingExecutor::new(None);
        let version = migrate(&exec).await.expect("migrate");
        assert_eq!(version, 2);
        let statements = exec.statements();
        for fragment in [
            "UPDATE memory SET memory_tier = 'fast' WHERE kind = 'observation'",
            "UPDATE memory SET memory_tier = 'slow' WHERE kind IN ['rule', 'constraint']",
            "UPDATE memory SET pinned = true WHERE kind IN ['rule', 'constraint']",
            "UPDATE memory SET decay_rate = 0.10 WHERE memory_tier = 'fast'",
            "UPDATE memory SET decay_rate = 0.002 WHERE memory_tier = 'slow'",
        ] {
            assert!(
                statements.iter().any(|s| s.contains(fragment)),
                "missing backfill fragment {fragment}: {statements:?}"
            );
        }
        // Migration 2 detaches the field (and its index) before the type
        // overwrite and restores the staged values afterwards: 4.0 refuses the
        // overwrite while a field names the type.
        let migration2 = statements
            .iter()
            .find(|s| s.contains("DEFINE TYPE OVERWRITE task_status"))
            .expect("migration 2 SQL");
        let position = |fragment: &str| {
            migration2
                .find(fragment)
                .unwrap_or_else(|| panic!("missing migration 2 fragment {fragment}"))
        };
        let stage = position("UPDATE task SET status_migrating = status");
        let detach_index = position("REMOVE INDEX IF EXISTS task_status_kind ON TABLE task");
        let detach_field = position("REMOVE FIELD IF EXISTS status ON TABLE task");
        let overwrite = position("DEFINE TYPE OVERWRITE task_status");
        let restore = position("UPDATE task SET status = status_migrating");
        assert!(stage < detach_index, "stage before detaching the field");
        assert!(
            detach_index < detach_field,
            "the index goes before the field"
        );
        assert!(
            detach_field < overwrite,
            "the type is free only after detach"
        );
        assert!(overwrite < restore, "restore after the type overwrite");
        assert!(
            migration2.contains("cancel_requested ON TABLE task"),
            "the A5 fence flag is declared by migration 2"
        );
        assert_eq!(
            exec.versions(),
            vec![1, 2],
            "versions are recorded in ascending order after success"
        );

        // Re-run on a store already at version 2: no migration SQL, no write.
        let exec = RecordingExecutor::new(Some(version_result(2)));
        let version = migrate(&exec).await.expect("re-migrate");
        assert_eq!(version, 2);
        assert_eq!(
            exec.statements().len(),
            2,
            "re-run must only define/read the version record: {:?}",
            exec.statements()
        );
        assert!(exec.versions().is_empty(), "no version write on a re-run");
    }

    // -----------------------------------------------------------------------
    // WQ-10 T1.2 — version comparison and the min-client-version gate.
    // -----------------------------------------------------------------------

    #[test]
    fn compare_versions_orders_numeric_parts() {
        assert_eq!(compare_versions("0.2.0", "0.2.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("0.2.1", "0.2.0"), Some(Ordering::Greater));
        assert_eq!(compare_versions("0.1.9", "0.2.0"), Some(Ordering::Less));
        // Numeric, not lexicographic: 10 > 9.
        assert_eq!(compare_versions("1.10.0", "1.9.9"), Some(Ordering::Greater));
        // Trailing zeros are insignificant.
        assert_eq!(compare_versions("1.0", "1.0.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("1", "1.0.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("1.0.1", "1"), Some(Ordering::Greater));
    }

    #[test]
    fn compare_versions_tolerates_prerelease_suffixes() {
        assert_eq!(
            compare_versions("0.2.0-rc1", "0.2.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("0.2.0", "0.2.0-beta.3"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("0.2.1+build.7", "0.2.0"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions(" 0.2.0 ", "0.2.0-dev"),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn compare_versions_rejects_unparseable_versions() {
        for (left, right) in [
            ("", "0.2.0"),
            ("nightly", "0.2.0"),
            ("v1.0", "1.0"),
            ("1..2", "1.2"),
            ("1.0.x", "1.0"),
            ("0.2.0", "latest"),
        ] {
            assert_eq!(
                compare_versions(left, right),
                None,
                "compare_versions({left:?}, {right:?})"
            );
        }
    }

    #[test]
    fn latest_version_is_the_head_of_the_shipped_history() {
        assert_eq!(latest_version(), 2);
        assert_eq!(
            latest_version(),
            MIGRATIONS.iter().map(|m| m.id).max().unwrap()
        );
    }

    #[tokio::test]
    async fn version_gate_refuses_an_old_client() {
        let exec = RecordingExecutor::new(None).with_min("0.3.0");
        let err = check_min_client_version(&exec, "0.2.9")
            .await
            .expect_err("old client");
        assert!(
            matches!(&err, DbError::ClientVersionTooOld { client, min } if client == "0.2.9" && min == "0.3.0"),
            "{err:?}"
        );
        assert!(
            err.to_string().contains("0.2.9") && err.to_string().contains("0.3.0"),
            "the error must name both versions: {err}"
        );
    }

    #[tokio::test]
    async fn version_gate_allows_equal_and_newer_clients() {
        let exec = RecordingExecutor::new(None).with_min("0.3.0");
        assert_eq!(
            check_min_client_version(&exec, "0.3.0")
                .await
                .expect("equal"),
            Some("0.3.0".to_string())
        );
        assert_eq!(
            check_min_client_version(&exec, "0.4.0-rc1")
                .await
                .expect("newer"),
            Some("0.3.0".to_string())
        );
    }

    #[tokio::test]
    async fn absent_gate_lets_every_client_through() {
        let exec = RecordingExecutor::new(None);
        assert_eq!(
            check_min_client_version(&exec, "0.0.1")
                .await
                .expect("no gate"),
            None
        );
    }

    /// An unparseable recorded minimum must not lock users out: warn, no gate.
    #[tokio::test]
    async fn unparseable_gate_does_not_block() {
        let exec = RecordingExecutor::new(None).with_min("nightly");
        assert_eq!(
            check_min_client_version(&exec, "0.2.0")
                .await
                .expect("unparseable gate is skipped"),
            Some("nightly".to_string())
        );
    }

    #[tokio::test]
    async fn record_min_client_version_never_lowers_the_gate() {
        let exec = RecordingExecutor::new(None).with_min("0.3.0");
        record_min_client_version(&exec, "0.2.0")
            .await
            .expect("lowering is a no-op");
        assert!(
            exec.min_versions().is_empty(),
            "an older version must not lower the gate: {:?}",
            exec.min_versions()
        );

        record_min_client_version(&exec, "0.3.0")
            .await
            .expect("equal version is written");
        record_min_client_version(&exec, "0.4.0")
            .await
            .expect("newer version is written");
        assert_eq!(exec.min_versions(), vec!["0.3.0", "0.4.0"]);
    }

    #[tokio::test]
    async fn record_min_client_version_rejects_an_empty_version() {
        let exec = RecordingExecutor::new(None);
        let err = record_min_client_version(&exec, "  ")
            .await
            .expect_err("empty version");
        assert!(err.to_string().contains("empty version"), "{err}");
        assert!(exec.min_versions().is_empty());
    }
}
