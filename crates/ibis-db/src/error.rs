//! Typed errors for the database layer.

use std::time::Duration;

/// Query/codec errors surfaced at the `Executor` / codec boundary.
///
/// Every decode failure carries the offending SQL statement excerpt so the
/// caller can pinpoint the mapping mismatch.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database client not initialized")]
    NotInitialized,
    #[error("query failed [{duration_ms}ms]: {message}")]
    Query { message: String, duration_ms: u64 },
    #[error("query timed out after {0:?}")]
    Timeout(Duration),
    #[error("failed to decode query result: {message}")]
    Decode { message: String },
    #[error("expected a single result, got {count} statements")]
    NotSingleResult { count: usize },
    /// WQ-8: a configured embedding dimension of zero is never valid (it
    /// would define zero-width DiskANN indexes and accept only empty vectors).
    #[error("invalid embedding dimension {dimension}: the dimension must be greater than zero")]
    InvalidEmbeddingDimension { dimension: usize },
    /// WQ-8: the live store already uses another embedding dimension. The
    /// DiskANN indexes are fixed at first boot, so a later boot with a
    /// different `ai.embedding.dimensions` cannot be honored.
    ///
    /// `store == 0` means the stored dimension could not be read (no metadata
    /// row and no parseable DiskANN `DIMENSION` clause).
    #[error(
        "embedding dimension mismatch: the store already uses {store}-dimensional vectors \
         (0 = dimension could not be read), but ai.embedding.dimensions is {configured}; \
         re-embed the store with {configured}-dimensional vectors, or restore the previous \
         dimension in ai.embedding.dimensions"
    )]
    EmbeddingDimensionMismatch { store: usize, configured: usize },
    /// WQ-8: one embedding vector does not match the store dimension. Vectors
    /// are never truncated or padded silently.
    #[error("embedding vector has {actual} dimensions but the store expects {expected}")]
    EmbeddingLengthMismatch { expected: usize, actual: usize },
    /// WQ-10 T1.2: the store was bootstrapped by a newer ibis and records a
    /// minimum client version this process does not meet. The schema may carry
    /// migrations this client does not know, so the boot is refused instead of
    /// reading (or writing) an unknown schema.
    #[error(
        "client version {client} is older than this store's minimum client version {min}: \
         upgrade ibis to {min} or newer before connecting"
    )]
    ClientVersionTooOld { client: String, min: String },
    /// WQ-10 T1.2: another client held the `schema` lease for the whole bounded
    /// wait and never finished the bootstrap (crashed owner, or a bootstrap
    /// slower than the configured wait).
    #[error(
        "timed out after {waited:?} waiting for the `{duty}` lease owner to finish the schema \
         bootstrap; check the other ibis processes on this database or retry"
    )]
    SchemaOwnerTimeout { duty: String, waited: Duration },
    /// WQ-10 T1.2: the lease was lost before the owner finished (expired and
    /// taken over, or the `owner`/`epoch` fence no longer matches). The owner
    /// stops before recording `min_client_version`.
    #[error(
        "lost the `{duty}` lease (owner {owner}, epoch {epoch}) before finishing; \
         another client took over — retry the boot"
    )]
    LeaseLost {
        duty: String,
        owner: String,
        epoch: i64,
    },
    #[error(transparent)]
    Surreal(#[from] surrealdb::Error),
}

impl DbError {
    /// Wraps a driver failure with the statement excerpt and duration.
    pub fn query(err: impl std::fmt::Display, sql: &str, duration: Duration) -> Self {
        let excerpt = sql_excerpt(sql);
        DbError::Query {
            message: format!("{err} [sql: {excerpt}]"),
            duration_ms: duration.as_millis() as u64,
        }
    }

    /// Builds a decode failure carrying the SQL statement excerpt.
    pub fn decode(err: impl std::fmt::Display, sql: &str) -> Self {
        let excerpt = sql_excerpt(sql);
        DbError::Decode {
            message: format!("{err} [sql: {excerpt}]"),
        }
    }
}

/// First ~120 chars of a SQL statement, whitespace-collapsed, for error context.
fn sql_excerpt(sql: &str) -> String {
    let collapsed = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cut = 120.min(collapsed.len());
    while !collapsed.is_char_boundary(cut) {
        cut -= 1;
    }
    collapsed[..cut].to_string()
}

/// Binary install/upgrade and embedded-process errors.
#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("archive error: {0}")]
    Archive(String),
    #[error("no compatible SurrealDB asset found for {os}/{arch} in release {tag}")]
    NoAsset {
        os: String,
        arch: String,
        tag: String,
    },
    #[error("could not parse surreal version output: {0}")]
    VersionOutput(String),
    #[error("embedded database did not open port {port} within {timeout:?}")]
    NotReady { port: u16, timeout: Duration },
    #[error("failed to start database process: {0}")]
    Spawn(String),
    #[error("failed to replace existing binary (locked?): {0}")]
    ReplaceBinary(String),
    #[error("{0}")]
    Other(String),
}
