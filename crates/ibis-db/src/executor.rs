//! The `Executor` trait and the live SurrealDB client.
//!
//! Contract:
//! - WebSocket `ws://…/rpc`, root sign-in, `USE NS/DB`, default timeout 300s.
//! - **Bounded conflict retry**: up to 3 attempts (2 retries) on a transient
//!   transaction conflict, with backoff `100*(i+1)ms`. SurrealDB 4.0 reports
//!   the conflict as `The query was not executed due to a failed transaction`;
//!   older builds say `transaction conflict` — both are retried.
//! - "already exists" errors demoted to debug logs.
//! - single-statement responses are unwrapped into [`QueryOutcome::Single`]
//!   (multi-statement batches stay per-statement in [`QueryOutcome::Multi`], Q8/Q10).

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use surrealdb::engine::any::{self, Any};
use surrealdb::Surreal;
use tokio::time::Instant;

use crate::error::DbError;
use crate::value::SurrealValue;

/// Default client timeout (`Client.Timeout: 300s).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// Retry policy constants: 3 attempts (2 retries) with linear backoff.
const MAX_ATTEMPTS: u32 = 3;
const BACKOFF_BASE_MS: u64 = 100;

/// Bound variables for [`Executor::smart_query`] (F-002: every content-bearing
/// query binds its values; string interpolation is reserved for identifiers).
pub type Vars = BTreeMap<String, surrealdb::types::Value>;

/// Builds a [`Vars`] map from `(key, value)` pairs.
pub fn vars(pairs: impl IntoIterator<Item = (impl Into<String>, impl SurrealValue)>) -> Vars {
    pairs
        .into_iter()
        .map(|(k, v)| (k.into(), v.into_value()))
        .collect()
}

/// The result of one `execute`/`smart_query` call.
///
/// Mirrors the original client's unwrap semantics: a single-statement response is
/// unwrapped to its result; multi-statement responses keep one entry per
/// statement (Q8/Q10).
#[derive(Debug, Clone)]
pub enum QueryOutcome {
    Single(surrealdb::types::Value),
    Multi(Vec<surrealdb::types::Value>),
}

impl QueryOutcome {
    /// Per-statement results (length 1 for [`QueryOutcome::Single`]).
    pub fn statements(&self) -> &[surrealdb::types::Value] {
        match self {
            QueryOutcome::Single(v) => std::slice::from_ref(v),
            QueryOutcome::Multi(v) => v,
        }
    }

    /// First statement result, if any.
    pub fn first(&self) -> Option<&surrealdb::types::Value> {
        match self {
            QueryOutcome::Single(v) => Some(v),
            QueryOutcome::Multi(v) => v.first(),
        }
    }

    /// Decodes the first statement result into typed rows (see [`crate::value::decode_row_list`]).
    pub fn rows<T: SurrealValue>(&self, sql: &str) -> Result<Vec<T>, DbError> {
        let empty = surrealdb::types::Value::None;
        crate::value::decode_row_list(self.first().unwrap_or(&empty), sql)
    }

    /// Decodes the first statement result into a single typed value.
    pub fn single<T: SurrealValue>(&self, sql: &str) -> Result<T, DbError> {
        let empty = surrealdb::types::Value::None;
        crate::value::decode_single(self.first().unwrap_or(&empty), sql)
    }

    /// Decodes a `SELECT VALUE id …` result into canonical record-ID strings (Q7).
    pub fn value_ids(&self, sql: &str) -> Result<Vec<String>, DbError> {
        let empty = surrealdb::types::Value::None;
        crate::value::decode_select_value_ids(self.first().unwrap_or(&empty), sql)
    }
}

/// Database access boundary.
///
/// Implementations must be usable from multiple tasks concurrently (`&self`).
/// Dropping the executor closes the underlying connection — the `Close`
/// maps to ownership in Rust.
#[async_trait]
pub trait Executor: Send + Sync {
    /// Executes raw SurrealQL with no bound variables (DDL, transactions).
    async fn execute(&self, sql: &str) -> Result<QueryOutcome, DbError>;

    /// Executes SurrealQL with bound variables — the default for every
    /// content-bearing statement (F-002).
    async fn smart_query(&self, sql: &str, vars: Vars) -> Result<QueryOutcome, DbError>;

    /// Typed convenience: `SELECT VALUE id FROM …` (Q7).
    async fn select_value_ids(&self, sql: &str) -> Result<Vec<String>, DbError> {
        self.smart_query(sql, Vars::new()).await?.value_ids(sql)
    }
}

/// Live SurrealDB executor over the crate's WebSocket client.
#[derive(Clone)]
pub struct SurrealDbExecutor {
    client: Surreal<Any>,
    timeout: Duration,
}

impl SurrealDbExecutor {
    /// Connects, signs in and selects the namespace/database
    /// (`NewClient, default timeout 300s).
    pub async fn connect(
        endpoint: &str,
        ns: &str,
        db_name: &str,
        user: &str,
        pass: &str,
    ) -> Result<Self, DbError> {
        tracing::info!("Connecting to SurrealDB at {endpoint}...");
        let client = any::connect(endpoint).await?;
        client
            .signin(surrealdb::opt::auth::Root {
                username: user.to_string(),
                password: pass.to_string(),
            })
            .await
            .map_err(|e| DbError::Query {
                message: format!("failed to signin: {e}"),
                duration_ms: 0,
            })?;
        // Concurrent scratch databases on one server can race the namespace
        // switch with a transient transaction conflict (seen in the live CI
        // gate: "Transaction conflict: Write conflict, retry the transaction").
        // Retry with the same bounded policy used for queries.
        let mut attempt = 0u32;
        loop {
            match client.use_ns(ns).use_db(db_name).await {
                Ok(_) => break,
                Err(error) => {
                    let message = error.to_string();
                    if is_retryable_conflict(&message) && attempt + 1 < MAX_ATTEMPTS {
                        attempt += 1;
                        let backoff = Duration::from_millis(BACKOFF_BASE_MS * u64::from(attempt));
                        tracing::debug!(
                            "USE NS/DB transaction conflict. Retrying ({attempt}/{MAX_ATTEMPTS}) after {backoff:?}..."
                        );
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(DbError::Query {
                        message: format!("failed to use ns/db: {error}"),
                        duration_ms: 0,
                    });
                }
            }
        }
        Ok(SurrealDbExecutor {
            client,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    /// Overrides the per-query timeout.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    async fn run(&self, sql: &str, variables: Vars) -> Result<QueryOutcome, DbError> {
        let started = Instant::now();
        let attempt = async {
            let mut query = self.client.query(sql);
            if !variables.is_empty() {
                query = query.bind(variables);
            }
            let mut response = query
                .await
                .map_err(|e| DbError::query(e, sql, started.elapsed()))?;
            response = response
                .check()
                .map_err(|e| DbError::query(e, sql, started.elapsed()))?;
            collect_outcome(response)
        };
        match tokio::time::timeout(self.timeout, attempt).await {
            Ok(inner) => inner,
            Err(_) => {
                tracing::debug!("SQL Cancelled/Timed Out during execution");
                Err(DbError::Timeout(self.timeout))
            }
        }
    }
}

/// Unwraps per-statement results following the original client contract.
fn collect_outcome(mut response: surrealdb::IndexedResults) -> Result<QueryOutcome, DbError> {
    let mut results = Vec::new();
    for idx in 0..response.num_statements() {
        let value: surrealdb::types::Value = response.take(idx).map_err(|e| DbError::Decode {
            message: format!("failed to take statement {idx}: {e}"),
        })?;
        results.push(value);
    }
    match results.pop() {
        Some(last) if results.is_empty() => Ok(QueryOutcome::Single(last)),
        Some(last) => {
            results.push(last);
            Ok(QueryOutcome::Multi(results))
        }
        None => Ok(QueryOutcome::Multi(results)),
    }
}

/// True when the error is a transient transaction conflict.
///
/// SurrealDB 4.0.0 reports the conflict as
/// `The query was not executed due to a failed transaction`; older builds use
/// the literal `transaction conflict`. Both are retryable; every other error is
/// surfaced immediately so the retry budget cannot mask real failures.
fn is_retryable_conflict(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("transaction conflict") || message.contains("failed transaction")
}

fn is_already_exists(message: &str) -> bool {
    message.to_lowercase().contains("already exists")
}

/// Runs one statement with the bounded conflict-retry policy.
///
/// The whole call is retried, which is safe because every transaction in this
/// codebase is sent as one `BEGIN TRANSACTION … COMMIT TRANSACTION` batch:
/// a retry re-runs the transaction from the start, never a half-applied one.
async fn retry_on_conflict<F, Fut>(
    mut attempt_fn: F,
    demote_already_exists: bool,
) -> Result<QueryOutcome, DbError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<QueryOutcome, DbError>>,
{
    for attempt in 0..MAX_ATTEMPTS {
        match attempt_fn().await {
            Ok(outcome) => {
                tracing::debug!("SQL SUCCESS");
                return Ok(outcome);
            }
            Err(err) => {
                let message = err.to_string();
                if is_retryable_conflict(&message) && attempt < MAX_ATTEMPTS - 1 {
                    tracing::warn!(
                        "SQL Transaction Conflict. Retrying ({}/{MAX_ATTEMPTS})...",
                        attempt + 1
                    );
                    tokio::time::sleep(Duration::from_millis(
                        BACKOFF_BASE_MS * u64::from(attempt + 1),
                    ))
                    .await;
                    continue;
                }
                if demote_already_exists && is_already_exists(&message) {
                    tracing::debug!("SQL (Already Exists): {message}");
                } else {
                    tracing::error!("SQL ERROR: {message}");
                }
                return Err(err);
            }
        }
    }
    unreachable!("retry loop always returns")
}

#[async_trait]
impl Executor for SurrealDbExecutor {
    async fn execute(&self, sql: &str) -> Result<QueryOutcome, DbError> {
        tracing::debug!("SQL: {sql}");
        retry_on_conflict(|| self.run(sql, Vars::new()), true).await
    }

    async fn smart_query(&self, sql: &str, v: Vars) -> Result<QueryOutcome, DbError> {
        tracing::debug!("SQL (Smart): {sql}");
        retry_on_conflict(|| self.run(sql, v.clone()), false).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// The exact shape SurrealDB 4.0.0 returns for a write-write conflict.
    fn conflict_4_0() -> DbError {
        DbError::Query {
            message: "The query was not executed due to a failed transaction \
                      [sql: UPSERT repo SET name = $name]"
                .into(),
            duration_ms: 1,
        }
    }

    fn non_retryable() -> DbError {
        DbError::Query {
            message: "There was a problem with the database: Field 'kind' is not defined".into(),
            duration_ms: 1,
        }
    }

    #[test]
    fn retryable_conflict_matches_surreal_4_failed_transaction() {
        assert!(is_retryable_conflict(
            "The query was not executed due to a failed transaction"
        ));
        // Case-insensitive, and still true when the driver wraps the message.
        assert!(is_retryable_conflict(
            "query failed: THE QUERY WAS NOT EXECUTED DUE TO A FAILED TRANSACTION"
        ));
    }

    #[test]
    fn retryable_conflict_keeps_legacy_transaction_conflict() {
        assert!(is_retryable_conflict(
            "Transaction conflict: retry the query"
        ));
    }

    #[test]
    fn retryable_conflict_rejects_unrelated_errors() {
        assert!(!is_retryable_conflict(&non_retryable().to_string()));
        assert!(!is_retryable_conflict(
            "Database index `memory_kind` already exists"
        ));
        assert!(!is_retryable_conflict("query timed out after 300s"));
        assert!(!is_retryable_conflict(""));
    }

    #[tokio::test]
    async fn conflict_retry_recovers_within_budget() {
        let attempts = AtomicU32::new(0);
        let result = retry_on_conflict(
            || {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt < 2 {
                        Err(conflict_4_0())
                    } else {
                        Ok(QueryOutcome::Single(surrealdb::types::Value::None))
                    }
                }
            },
            false,
        )
        .await;
        assert!(result.is_ok(), "two transient conflicts must recover");
        assert_eq!(attempts.load(Ordering::SeqCst), MAX_ATTEMPTS);
    }

    #[tokio::test]
    async fn conflict_retry_is_bounded() {
        let attempts = AtomicU32::new(0);
        let result = retry_on_conflict(
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async { Err(conflict_4_0()) }
            },
            false,
        )
        .await;
        assert!(
            result.is_err(),
            "a persistent conflict must surface, never loop forever"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            MAX_ATTEMPTS,
            "the retry budget is exactly MAX_ATTEMPTS attempts"
        );
    }

    #[tokio::test]
    async fn non_retryable_error_is_not_retried() {
        let attempts = AtomicU32::new(0);
        let result = retry_on_conflict(
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async { Err(non_retryable()) }
            },
            true,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "non-transient errors must not consume the retry budget"
        );
    }
}
