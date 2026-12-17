//! Memory dynamics repository — the subsystem's only SQL surface (WQ-9
//! `T1.3`).
//!
//! This module is a thin, deterministic data-access layer over the T1.1 DDL
//! ([`ibis_db::schema`]): it never computes surprise, momentum, decay or the
//! glial boost (those live in `T2.x`/`T3.x`), it only loads and persists their
//! state.
//!
//! # Invariants
//!
//! - **Bound values, interpolated identifiers only.** Every content-bearing
//!   value rides a `$var`; the only interpolated strings are record ids that
//!   passed [`ibis_db::ids::is_safe_record_id`] (F-002).
//! - **`time::now()` is the only clock.** Timestamps are produced by the
//!   server, never by the process, so a skewed client clock cannot reorder the
//!   store.
//! - **The dimension is a parameter.** `dim` is the boot's effective embedding
//!   dimension (`ai.embedding.dimensions` → `system:embedding`), never the
//!   legacy 768 constant; every slot/momentum vector is validated against it
//!   and never truncated or padded silently.
//! - **Atomic writes.** A cluster slot state is one statement (an `UPSERT`, or
//!   an `UPDATE … WHERE updated_at = $expected` compare-and-set); a buffer
//!   flush is one `BEGIN TRANSACTION … COMMIT TRANSACTION` batch, so it is
//!   all-or-nothing.
//! - **Idempotent edges.** `co_activated` ids are
//!   `co_activated:<sha256(in|out)[..16]>`, so replaying a flush cannot create
//!   a duplicate edge: the write is `DELETE <id>; RELATE … SET id = <id>` in
//!   one transaction.
//!
//! # Concurrency
//!
//! [`upsert_cluster`] takes a [`ClusterExpect`]: [`ClusterExpect::Any`] is a
//! blind `UPSERT` (last writer wins, one row per deterministic id) and
//! [`ClusterExpect::Version`] is an optimistic CAS on the row's `updated_at`
//! (the version token). [`mutate_cluster`] wraps the load → mutate → CAS cycle
//! with a bounded retry budget, so two writers incrementing the same cluster
//! compose instead of losing one update.
//!
//! # Surface (spec §3.2 `T1.3`)
//!
//! | Function | Purpose |
//! |---|---|
//! | [`load_cluster`] / [`load_cluster_by_key`] | slot state read |
//! | [`upsert_cluster`] | slot state write (`UPSERT` or CAS) |
//! | [`mutate_cluster`] | atomic load → mutate → CAS |
//! | [`relate_co_activated`] | idempotent `co_activated` edge |
//! | [`load_synapse`] / [`update_synapse`] | tripartite synapse state |
//! | [`flush_buffer_batch`] | atomic batched flush (accesses + edges + clusters) |
//! | [`load_edges_for_spreading`] | bounded edge prefetch for spreading activation |

use std::collections::BTreeSet;

use ibis_db::executor::{Executor, Vars};
use ibis_db::tables::{MemoryClusterRow, MemoryClusterSlotRow};
use ibis_db::value::{Datetime, RecordId, Value, F64, I64};

/// Tripartite synapse state (the T1.2 model): re-exported so callers of this
/// repository need a single import path for the state they read and write.
pub use ibis_db::tables::SynapseState;

use crate::error::{Result, SearchError};
use crate::memory::dynamics::decode_cluster_slots;
use crate::rows;

/// Table holding the multi-slot associative fast weights.
pub const CLUSTER_TABLE: &str = "memory_cluster";
/// WQ-9 T3.3: per-slot fallback table (one row per slot, ~768 values).
pub const CLUSTER_SLOT_TABLE: &str = "memory_cluster_slot";
/// The co-activation edge table (memory → memory|symbol|file_chunk|issue).
pub const CO_ACTIVATED_EDGE: &str = "co_activated";
/// The provenance edge table (memory → source_file|file_chunk|commit|issue|memory).
pub const DERIVED_FROM_EDGE: &str = "derived_from";
/// The access log table (D5: no `session` table).
pub const MEMORY_ACCESS_TABLE: &str = "memory_access";

/// Hex characters of the SHA-256 digest used in deterministic record ids
/// (spec §2.2.6 / §2.3.1: `sha256(…)[..16]`).
pub const ID_HEX_LEN: usize = 16;

/// Upper bound on the edges one spreading-activation prefetch returns
/// (spec §2.3.6: the candidate window is bounded to 50; this is the hard cap).
pub const MAX_SPREADING_EDGES: usize = 2_000;

/// Upper bound on the entries of one buffer flush. The buffer flushes every
/// 2 s / 256 entries (§2.4.2); this guard keeps a pathological batch from
/// building an unbounded transaction.
pub const MAX_FLUSH_ENTRIES: usize = 4_096;

/// Bounded load → mutate → CAS rounds of [`mutate_cluster`].
pub const MAX_CLUSTER_CAS_ATTEMPTS: usize = 32;

/// Bounded retries for a transient write-write conflict on an edge write
/// (SurrealDB reports it as a failed transaction). The buffer flush and the
/// idempotent `co_activated` write must survive two writers touching the same
/// edge, so the repository retries with a jittered backoff on top of the
/// executor's own bounded retry.
pub const MAX_TRANSIENT_ATTEMPTS: usize = 5;

/// DDL default of `co_activated.synaptic_weight` / `derived_from.synaptic_weight`.
pub const DEFAULT_SYNAPTIC_WEIGHT: f64 = 1.0;
/// DDL default of `co_activated.glial_trace` / `derived_from.glial_trace`.
pub const DEFAULT_GLIAL_TRACE: f64 = 0.0;
/// DDL default of `co_activated.coactivation_count` / `derived_from.coactivation_count`.
pub const DEFAULT_COACTIVATION_COUNT: i64 = 1;

/// `memory_access.channel` domain (DDL comment: vector|lexical|context|expand|manual).
pub const ACCESS_CHANNELS: [&str; 5] = ["vector", "lexical", "context", "expand", "manual"];

/// Tables a `co_activated` edge may point at (DDL `record<memory | symbol |
/// file_chunk | issue>`).
pub const CO_ACTIVATED_TARGET_TABLES: [&str; 4] = ["memory", "symbol", "file_chunk", "issue"];

// ---------------------------------------------------------------------------
// Deterministic identifiers (pure)
// ---------------------------------------------------------------------------

/// Lowercase hex of the SHA-256 digest of `value`, truncated to `len` chars.
fn sha256_hex(value: &str, len: usize) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.truncate(len);
    hex
}

/// Deterministic `memory_cluster` record id for a hierarchical cluster key
/// (spec §2.3.1): `memory_cluster:<sha256(key)[..16]>`.
///
/// The key already carries project + scope (`memory:{project}:{scope}:…`), so
/// the id is globally unique; `anchor_key` on the row keeps the readable form.
pub fn cluster_record_id(anchor_key: &str) -> String {
    ibis_db::ids::format_record_id(CLUSTER_TABLE, &sha256_hex(anchor_key, ID_HEX_LEN))
}

/// Deterministic `co_activated` edge id for a pair (spec §2.2.6):
/// `co_activated:<sha256(in|out)[..16]>`.
///
/// Order matters (`in` is the memory, `out` the co-activated target), which is
/// what makes a replayed flush idempotent: the second write targets the same
/// record id instead of appending a new edge.
pub fn co_activated_edge_id(from: &str, to: &str) -> String {
    ibis_db::ids::format_record_id(
        CO_ACTIVATED_EDGE,
        &sha256_hex(&format!("{from}|{to}"), ID_HEX_LEN),
    )
}

/// Strips the angle-bracket (or backtick) wrapping from a rendered record id so
/// two renderings of the same record compare equal
/// (`memory:⟨mem_x⟩` → `memory:mem_x`).
pub fn plain_record_id(id: &str) -> String {
    match id.split_once(':') {
        Some((table, key)) => format!("{table}:{}", unwrap_record_key(key.trim())),
        None => id.trim().to_string(),
    }
}

/// Unwraps a record key (`⟨k⟩` or `` `k` ``); a bare key is returned as-is.
fn unwrap_record_key(key: &str) -> &str {
    for (open, close) in [('⟨', '⟩'), ('`', '`')] {
        if key.starts_with(open) && key.ends_with(close) && key.len() > open.len_utf8() {
            return &key[open.len_utf8()..key.len() - close.len_utf8()];
        }
    }
    key
}

/// Validates a record id and returns its `(table, simple key)` pair.
///
/// Array ids (`file_chunk:[…]`) are valid record references but cannot be
/// bound as a typed `record<…>` value, so they are rejected here with a clear
/// message instead of being silently mistyped.
fn simple_record_parts(id: &str) -> Result<(&str, String)> {
    if !ibis_db::ids::is_safe_record_id(id) {
        return Err(SearchError::other(format!(
            "dynamics repository: unsafe record id {id:?}"
        )));
    }
    let (table, key) = id.split_once(':').expect("validated record id has a table");
    let key = unwrap_record_key(key.trim());
    if key.starts_with('[') {
        return Err(SearchError::other(format!(
            "dynamics repository: array record id {id:?} cannot be bound as a typed record"
        )));
    }
    Ok((table, key.to_string()))
}

/// Binds a rendered record id as a typed `record<…>` value (Q3: typed record
/// fields reject string coercion).
fn record_value(id: &str, expected_table: Option<&str>) -> Result<Value> {
    let (table, key) = simple_record_parts(id)?;
    if let Some(expected) = expected_table {
        if table != expected {
            return Err(SearchError::other(format!(
                "dynamics repository: expected a {expected} record id, got {id:?}"
            )));
        }
    }
    Ok(Value::RecordId(RecordId::new(table, key)))
}

fn validate_cluster_id(id: &str) -> Result<()> {
    let (table, _) = simple_record_parts(id)?;
    if table != CLUSTER_TABLE {
        return Err(SearchError::other(format!(
            "dynamics repository: expected a {CLUSTER_TABLE} record id, got {id:?}"
        )));
    }
    Ok(())
}

fn validate_edge_id(id: &str) -> Result<()> {
    let (table, _) = simple_record_parts(id)?;
    if table != CO_ACTIVATED_EDGE && table != DERIVED_FROM_EDGE {
        return Err(SearchError::other(format!(
            "dynamics repository: expected a {CO_ACTIVATED_EDGE} or {DERIVED_FROM_EDGE} edge id, got {id:?}"
        )));
    }
    Ok(())
}

/// Validates a record id without binding it (the RELATE endpoints are
/// interpolated identifiers, so they only need the safety check).
fn validate_any_record_id(id: &str) -> Result<()> {
    if !ibis_db::ids::is_safe_record_id(id) {
        return Err(SearchError::other(format!(
            "dynamics repository: unsafe record id {id:?}"
        )));
    }
    Ok(())
}

fn table_of(id: &str) -> &str {
    id.split_once(':').map(|(table, _)| table).unwrap_or("")
}

/// True when the database refused a write because of a transient write-write
/// conflict (SurrealDB 4.0: `The query was not executed due to a failed
/// transaction`; older builds: `transaction conflict`).
fn is_transient_conflict(err: &ibis_db::DbError) -> bool {
    match err {
        ibis_db::DbError::Query { message, .. } => {
            let message = message.to_lowercase();
            message.contains("transaction conflict") || message.contains("failed transaction")
        }
        _ => false,
    }
}

/// Small jittered backoff: concurrent writers must desynchronize instead of
/// re-colliding on the same tick.
fn retry_delay(attempt: usize) -> std::time::Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    std::time::Duration::from_millis(2 * attempt as u64 + 1 + u64::from(nanos % 7))
}

/// Runs one built statement, retrying a transient conflict with backoff.
///
/// The statement is rebuilt per attempt (a retry is rare and the payload is
/// never cloned on the happy path).
async fn run_transient<F>(exec: &dyn Executor, mut build: F) -> Result<()>
where
    F: FnMut() -> Result<(String, Vars)>,
{
    for attempt in 0..MAX_TRANSIENT_ATTEMPTS {
        let (sql, vars) = build()?;
        match exec.smart_query(&sql, vars).await {
            Ok(_) => return Ok(()),
            Err(err) if is_transient_conflict(&err) && attempt + 1 < MAX_TRANSIENT_ATTEMPTS => {
                tokio::time::sleep(retry_delay(attempt + 1)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    unreachable!("the transient retry loop always returns")
}

// ---------------------------------------------------------------------------
// Cluster state
// ---------------------------------------------------------------------------

/// The identity of one `memory_cluster` row (§2.3.1).
///
/// `anchor_key` is the readable hierarchical key
/// (`memory:{project}:{scope}:{workstream|issue|dir}:{kind}`); the record id is
/// derived from it by [`cluster_record_id`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterKey {
    pub project: String,
    /// WQ-13 B6: the **assigned** `repo:<ulid>` the cluster belongs to.
    ///
    /// `project` stays the readable cluster-key part (a sanitized display
    /// label); it is never re-derived into a repo id. Empty = the caller has
    /// no assigned id (a legacy/test key); a write then refuses instead of
    /// minting a name-derived record.
    pub repo_id: String,
    pub scope: String,
    pub anchor_kind: String,
    pub anchor_key: String,
}

impl ClusterKey {
    pub fn new(
        project: impl Into<String>,
        scope: impl Into<String>,
        anchor_kind: impl Into<String>,
        anchor_key: impl Into<String>,
    ) -> Self {
        ClusterKey {
            project: project.into(),
            repo_id: String::new(),
            scope: scope.into(),
            anchor_kind: anchor_kind.into(),
            anchor_key: anchor_key.into(),
        }
    }

    /// Attaches the assigned repo id (WQ-13 B6). A display name is not
    /// accepted: only a `repo:` record reference canonicalizes.
    pub fn with_repo_id(mut self, repo_id: impl Into<String>) -> Self {
        let raw = repo_id.into();
        self.repo_id = ibis_db::ids::canonical_repo_ref(&raw).unwrap_or_default();
        self
    }

    /// Deterministic record id of this cluster.
    pub fn record_id(&self) -> String {
        cluster_record_id(&self.anchor_key)
    }

    fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("project", &self.project),
            ("scope", &self.scope),
            ("anchor_kind", &self.anchor_kind),
            ("anchor_key", &self.anchor_key),
        ] {
            if value.trim().is_empty() {
                return Err(SearchError::other(format!(
                    "memory cluster: {field} must not be empty"
                )));
            }
            if value.chars().any(char::is_control) {
                return Err(SearchError::other(format!(
                    "memory cluster: {field} must not contain control characters"
                )));
            }
        }
        Ok(())
    }
}

/// One decoded `memory_cluster` row: the multi-slot fast-weight state plus the
/// bookkeeping the later waves read.
///
/// `slots` is decoded from the flat `K × dim` array; `updated_at` is the
/// optimistic-concurrency version token.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterState {
    pub id: String,
    /// WQ-10 T2.3: the semantic project key (`host/org/repo` or a legacy
    /// name). Kept separate from the rendered `repo:` id so a per-slot write
    /// can rebuild the same project record id.
    pub project_key: String,
    /// Rendered `repo:⟨…⟩` record id (canonical interpolatable form).
    pub project: Option<String>,
    pub scope: Option<String>,
    pub anchor_kind: Option<String>,
    pub anchor_key: Option<String>,
    pub slots: Vec<Vec<f32>>,
    pub slot_weights: Vec<f32>,
    pub momentum_vec: Vec<f32>,
    pub momentum_acc: f64,
    pub member_count: i64,
    pub surprise_mean: f64,
    pub surprise_m2: f64,
    pub last_event_at: Option<Datetime>,
    pub last_reflection_at: Option<Datetime>,
    pub reflection_cooldown_secs: i64,
    pub updated_at: Option<Datetime>,
    /// WQ-9 T3.3: slot indices mutated since the last load/flush. Not
    /// persisted on the cluster row; the repository writes only these
    /// `memory_cluster_slot` rows. Empty = a full write (creation/tests).
    pub dirty_slots: BTreeSet<usize>,
}

impl ClusterState {
    /// Empty state for a cluster that has no row yet (no slot allocated).
    pub fn new(id: &str, key: &ClusterKey) -> Self {
        ClusterState {
            id: id.to_string(),
            project_key: key.project.clone(),
            // WQ-13 B6: the row carries the assigned repo id verbatim; the
            // cluster-key part is a readable label, never an identity.
            project: (!key.repo_id.trim().is_empty()).then(|| key.repo_id.clone()),
            scope: Some(key.scope.clone()),
            anchor_kind: Some(key.anchor_kind.clone()),
            anchor_key: Some(key.anchor_key.clone()),
            slots: Vec::new(),
            slot_weights: Vec::new(),
            momentum_vec: Vec::new(),
            momentum_acc: 0.0,
            member_count: 0,
            surprise_mean: 0.0,
            surprise_m2: 0.0,
            last_event_at: None,
            last_reflection_at: None,
            reflection_cooldown_secs: 600,
            updated_at: None,
            dirty_slots: BTreeSet::new(),
        }
    }

    /// Marks one slot as mutated for the next per-slot write.
    pub fn mark_slot_dirty(&mut self, index: usize) {
        self.dirty_slots.insert(index);
    }

    /// Number of allocated slots (`K`).
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Optimistic-concurrency version token (`None` = row not persisted yet).
    pub fn version(&self) -> Option<Datetime> {
        self.updated_at
    }

    /// Full-state write payload for this state (version = `updated_at`).
    pub fn to_upsert(&self) -> Result<ClusterUpsert> {
        let key = ClusterKey::new(
            self.project_key.clone(),
            self.scope.clone().unwrap_or_default(),
            self.anchor_kind.clone().unwrap_or_default(),
            self.anchor_key.clone().unwrap_or_default(),
        )
        .with_repo_id(self.project.clone().unwrap_or_default());
        Ok(ClusterUpsert {
            id: self.id.clone(),
            key,
            slots: self.slots.clone(),
            slot_weights: self.slot_weights.clone(),
            momentum_vec: self.momentum_vec.clone(),
            momentum_acc: self.momentum_acc,
            member_count: self.member_count,
            surprise_mean: self.surprise_mean,
            surprise_m2: self.surprise_m2,
            last_reflection_at: self.last_reflection_at,
            dirty_slots: if self.dirty_slots.is_empty() {
                None
            } else {
                Some(self.dirty_slots.iter().copied().collect())
            },
        })
    }

    fn from_row(id: &str, row: &MemoryClusterRow, dim: usize) -> Result<Self> {
        let slots = decode_cluster_slots(row, dim)?;
        let slot_weights: Vec<f32> = row
            .slot_weights
            .as_ref()
            .map(|weights| weights.iter().map(|w| w.0 as f32).collect())
            .unwrap_or_default();
        if !slots.is_empty() && !slot_weights.is_empty() && slot_weights.len() != slots.len() {
            return Err(SearchError::other(format!(
                "memory cluster {id}: {} slot weights for {} slots",
                slot_weights.len(),
                slots.len()
            )));
        }
        let momentum_vec: Vec<f32> = row
            .momentum_vec
            .as_ref()
            .map(|m| m.0.clone())
            .unwrap_or_default();
        if !momentum_vec.is_empty() && momentum_vec.len() != dim {
            return Err(SearchError::other(format!(
                "memory cluster {id}: momentum_vec has {} values, expected {dim}",
                momentum_vec.len()
            )));
        }
        Ok(ClusterState {
            id: id.to_string(),
            project_key: project_key_of_row(row),
            project: row.project.as_ref().map(ibis_db::ids::format_record),
            scope: row.scope.clone(),
            anchor_kind: row.anchor_kind.clone(),
            anchor_key: row.anchor_key.clone(),
            slots,
            slot_weights,
            momentum_vec,
            momentum_acc: row.momentum_acc.map(|v| v.0).unwrap_or(0.0),
            member_count: row.member_count.map(|v| v.0).unwrap_or(0),
            surprise_mean: row.surprise_mean.map(|v| v.0).unwrap_or(0.0),
            surprise_m2: row.surprise_m2.map(|v| v.0).unwrap_or(0.0),
            last_event_at: row.last_event_at,
            last_reflection_at: row.last_reflection_at,
            reflection_cooldown_secs: row.reflection_cooldown_secs.map(|v| v.0).unwrap_or(600),
            updated_at: row.updated_at,
            dirty_slots: BTreeSet::new(),
        })
    }

    /// WQ-9 T3.3: builds the state from the cluster bookkeeping row plus the
    /// per-slot rows (`memory_cluster_slot`).
    fn from_row_with_slots(
        id: &str,
        row: &MemoryClusterRow,
        slots: Vec<Vec<f32>>,
        slot_weights: Vec<f32>,
        dim: usize,
    ) -> Result<Self> {
        let mut state = Self::from_row(id, row, dim)?;
        if slot_weights.len() != slots.len() {
            return Err(SearchError::other(format!(
                "memory cluster {id}: {} slot weights for {} slots",
                slot_weights.len(),
                slots.len()
            )));
        }
        for (index, slot) in slots.iter().enumerate() {
            if slot.len() != dim {
                return Err(SearchError::other(format!(
                    "memory cluster {id}: slot {index} has {} values, expected {dim}",
                    slot.len()
                )));
            }
        }
        state.slots = slots;
        state.slot_weights = slot_weights;
        Ok(state)
    }
}

/// Recovers the raw project name from a rendered `repo:⟨…⟩` id.
fn repo_key_of(rendered: &str) -> String {
    let key = rendered
        .strip_prefix("repo:")
        .unwrap_or(rendered)
        .trim()
        .trim_start_matches('⟨')
        .trim_end_matches('⟩');
    key.to_string()
}

/// Recovers the semantic project key from the readable anchor key
/// (`memory:{project}:{scope}:…`, `file:{project}:…`, `issue:{project}:…`,
/// `session:{project}:…`, `project:{project}:{scope}`). Falls back to the
/// rendered `repo:` id when the anchor key is absent/legacy.
fn project_key_of_row(row: &MemoryClusterRow) -> String {
    if let Some(anchor) = row.anchor_key.as_deref() {
        let mut parts = anchor.splitn(3, ':');
        let _kind = parts.next();
        if let Some(project) = parts.next().map(str::trim).filter(|p| !p.is_empty()) {
            return project.to_string();
        }
    }
    row.project
        .as_ref()
        .map(ibis_db::ids::format_record)
        .map(|rendered| repo_key_of(&rendered))
        .unwrap_or_default()
}

/// The full slot state to persist (one write per cluster per flush, §2.3.2).
///
/// `slots` is `K × dim` (the flat encoding is the repository's job);
/// `slot_weights` is `K` long and `momentum_vec` is `dim` long or empty.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterUpsert {
    pub id: String,
    pub key: ClusterKey,
    pub slots: Vec<Vec<f32>>,
    pub slot_weights: Vec<f32>,
    pub momentum_vec: Vec<f32>,
    pub momentum_acc: f64,
    pub member_count: i64,
    pub surprise_mean: f64,
    pub surprise_m2: f64,
    /// WQ-9 T3.3: the cooldown timestamp the buffered claim set; persisted by
    /// the next flush so a restart does not lose the window.
    pub last_reflection_at: Option<Datetime>,
    /// WQ-9 T3.3: `Some(indices)` writes only those `memory_cluster_slot`
    /// rows; `None` writes every slot (creation/full state).
    pub dirty_slots: Option<Vec<usize>>,
}

impl ClusterUpsert {
    /// New empty cluster payload for `key`.
    pub fn new(key: ClusterKey) -> Self {
        ClusterUpsert {
            id: key.record_id(),
            key,
            slots: Vec::new(),
            slot_weights: Vec::new(),
            momentum_vec: Vec::new(),
            momentum_acc: 0.0,
            member_count: 0,
            surprise_mean: 0.0,
            surprise_m2: 0.0,
            last_reflection_at: None,
            dirty_slots: None,
        }
    }

    /// Rebuilds the in-memory state from a payload (used by the T3.3 buffer to
    /// restore a batch after a failed flush).
    pub fn to_state(&self, dim: usize) -> Result<ClusterState> {
        let mut state = ClusterState::new(&self.id, &self.key);
        state.slots = self.slots.clone();
        state.slot_weights = self.slot_weights.clone();
        state.momentum_vec = self.momentum_vec.clone();
        state.momentum_acc = self.momentum_acc;
        state.member_count = self.member_count;
        state.surprise_mean = self.surprise_mean;
        state.surprise_m2 = self.surprise_m2;
        state.last_reflection_at = self.last_reflection_at;
        if self.slots.iter().any(|slot| slot.len() != dim) {
            return Err(SearchError::other(format!(
                "memory cluster {}: restored slot has the wrong dimension {dim}",
                self.id
            )));
        }
        Ok(state)
    }
}

/// The concurrency contract of one cluster write.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ClusterExpect {
    /// Blind write: `UPSERT` (last writer wins, exactly one row per id).
    #[default]
    Any,
    /// Optimistic CAS: apply only when the stored `updated_at` still equals
    /// this version (the value [`ClusterState::version`] returned).
    Version(Datetime),
}

impl From<Option<Datetime>> for ClusterExpect {
    fn from(version: Option<Datetime>) -> Self {
        match version {
            Some(version) => ClusterExpect::Version(version),
            None => ClusterExpect::Any,
        }
    }
}

/// Loads one cluster by record id; `None` when the row does not exist.
///
/// WQ-9 T3.3: the slot vectors live in `memory_cluster_slot` (one row per
/// slot); the legacy flat `slots` array on the cluster row is read only when
/// no slot rows exist yet (pre-T3.3 data). The cluster row itself is small, so
/// the ~600 ms flat-array rewrite disappears.
pub async fn load_cluster(
    exec: &dyn Executor,
    id: &str,
    dim: usize,
) -> Result<Option<ClusterState>> {
    validate_cluster_id(id)?;
    let sql = format!("SELECT * FROM {id};");
    let rows: Vec<MemoryClusterRow> = exec.smart_query(&sql, Vars::new()).await?.rows(&sql)?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let slot_sql =
        format!("SELECT * FROM {CLUSTER_SLOT_TABLE} WHERE cluster = {id} ORDER BY slot_index;");
    let slot_rows: Vec<MemoryClusterSlotRow> = exec
        .smart_query(&slot_sql, Vars::new())
        .await?
        .rows(&slot_sql)?;
    if slot_rows.is_empty() {
        return ClusterState::from_row(id, &row, dim).map(Some);
    }
    let mut slots: Vec<Vec<f32>> = Vec::with_capacity(slot_rows.len());
    let mut weights: Vec<f32> = Vec::with_capacity(slot_rows.len());
    for slot_row in slot_rows {
        let index = slot_row.slot_index.map(|value| value.0).unwrap_or(-1);
        if index < 0 || index as usize != slots.len() {
            return Err(SearchError::other(format!(
                "memory cluster {id}: slot row index {index} is not contiguous at {}",
                slots.len()
            )));
        }
        let flat = slot_row
            .slot
            .map(|embedding| embedding.0)
            .unwrap_or_default();
        let decoded = crate::memory::dynamics::decode_slots(&flat, dim)?;
        let Some(slot) = decoded.into_iter().next() else {
            return Err(SearchError::other(format!(
                "memory cluster {id}: slot {index} has no values"
            )));
        };
        slots.push(slot);
        weights.push(slot_row.weight.map(|value| value.0 as f32).unwrap_or(0.0));
    }
    ClusterState::from_row_with_slots(id, &row, slots, weights, dim).map(Some)
}

/// Loads one cluster by its hierarchical key (§2.3.1).
pub async fn load_cluster_by_key(
    exec: &dyn Executor,
    key: &ClusterKey,
    dim: usize,
) -> Result<Option<ClusterState>> {
    key.validate()?;
    load_cluster(exec, &key.record_id(), dim).await
}

/// Persists one cluster slot state.
///
/// Returns the freshly written state (the server re-decoded row, so
/// `updated_at` is the new version token), or `None` when a
/// [`ClusterExpect::Version`] CAS did not match (the caller re-loads and
/// retries; [`mutate_cluster`] does that for you).
pub async fn upsert_cluster(
    exec: &dyn Executor,
    dim: usize,
    upsert: &ClusterUpsert,
    expect: ClusterExpect,
) -> Result<Option<ClusterState>> {
    // WQ-9 T3.3: metadata + per-slot rows in one transaction. The versioned
    // form writes the slots only when the CAS applied, so a losing writer
    // cannot leave stale slot bytes behind the winner's version.
    let (batch, vars) = cluster_write_batch(upsert, &expect, dim)?;
    let outcome = exec.smart_query(&batch, vars).await?;
    let last = outcome.statements().last().cloned().unwrap_or(Value::None);
    let rows: Vec<MemoryClusterRow> = ibis_db::value::decode_row_list(&last, &batch)?;
    match expect {
        ClusterExpect::Version(_) => {
            // `RETURN $applied` is the row our CAS updated: empty means a
            // concurrent writer won and no slot row was written.
            if rows.is_empty() {
                return Ok(None);
            }
        }
        ClusterExpect::Any => {
            if rows.is_empty() {
                return Ok(None);
            }
        }
    }
    load_cluster(exec, &upsert.id, dim).await
}

/// Atomic load → mutate → CAS cycle on one cluster.
///
/// The closure receives the current state (or an empty one for a new cluster)
/// and mutates it in place; the write is a CAS on the loaded version, so a
/// concurrent writer's update is never silently overwritten: the loser
/// re-loads and re-applies the mutation (bounded by
/// [`MAX_CLUSTER_CAS_ATTEMPTS`]).
pub async fn mutate_cluster<F>(
    exec: &dyn Executor,
    dim: usize,
    key: &ClusterKey,
    mut mutate: F,
) -> Result<ClusterState>
where
    F: FnMut(&mut ClusterState) -> Result<()>,
{
    key.validate()?;
    let id = key.record_id();
    for attempt in 0..MAX_CLUSTER_CAS_ATTEMPTS {
        let current = load_cluster(exec, &id, dim).await?;
        let mut state = match current {
            Some(state) => state,
            None => ClusterState::new(&id, key),
        };
        mutate(&mut state)?;
        let upsert = state.to_upsert()?;
        if let Some(written) = upsert_cluster(exec, dim, &upsert, state.version().into()).await? {
            return Ok(written);
        }
        if attempt + 1 < MAX_CLUSTER_CAS_ATTEMPTS {
            tokio::time::sleep(retry_delay(attempt + 1)).await;
        }
    }
    Err(SearchError::other(format!(
        "memory cluster {id}: slot state update lost {MAX_CLUSTER_CAS_ATTEMPTS} CAS rounds"
    )))
}

/// `SET` clause + bound vars of one cluster write (pure; unit-tested).
fn cluster_set_clause(
    upsert: &ClusterUpsert,
    dim: usize,
    prefix: &str,
    vars: &mut Vars,
) -> Result<String> {
    upsert.key.validate()?;
    validate_cluster_id(&upsert.id)?;
    if upsert.member_count < 0 {
        return Err(SearchError::other(
            "memory cluster: member_count must not be negative",
        ));
    }
    for (field, value) in [
        ("momentum_acc", upsert.momentum_acc),
        ("surprise_mean", upsert.surprise_mean),
        ("surprise_m2", upsert.surprise_m2),
    ] {
        if !value.is_finite() {
            return Err(SearchError::other(format!(
                "memory cluster: {field} must be finite, got {value}"
            )));
        }
    }
    for (index, slot) in upsert.slots.iter().enumerate() {
        if slot.iter().any(|value| !value.is_finite()) {
            return Err(SearchError::other(format!(
                "memory cluster: slot {index} carries a non-finite value"
            )));
        }
    }
    if !upsert.slot_weights.is_empty() && upsert.slot_weights.len() != upsert.slots.len() {
        return Err(SearchError::other(format!(
            "memory cluster: {} slot weights for {} slots",
            upsert.slot_weights.len(),
            upsert.slots.len()
        )));
    }
    if upsert.slot_weights.iter().any(|value| !value.is_finite()) {
        return Err(SearchError::other(
            "memory cluster: slot weights must be finite",
        ));
    }
    if !upsert.momentum_vec.is_empty() && upsert.momentum_vec.len() != dim {
        return Err(SearchError::other(format!(
            "memory cluster: momentum_vec has {} values, expected {dim}",
            upsert.momentum_vec.len()
        )));
    }
    if upsert.momentum_vec.iter().any(|value| !value.is_finite()) {
        return Err(SearchError::other(
            "memory cluster: momentum_vec must be finite",
        ));
    }

    // WQ-13 B6: the cluster row's `project` is the assigned repo id. A key
    // without one cannot be written (a display name never becomes an id).
    if upsert.key.repo_id.trim().is_empty() {
        return Err(SearchError::other(
            "memory cluster: an assigned repo id is required",
        ));
    }
    vars.insert(
        format!("{prefix}project"),
        record_value(&upsert.key.repo_id, Some("repo"))?,
    );
    vars.insert(
        format!("{prefix}scope"),
        Value::from_t(upsert.key.scope.as_str()),
    );
    vars.insert(
        format!("{prefix}anchor_kind"),
        Value::from_t(upsert.key.anchor_kind.as_str()),
    );
    vars.insert(
        format!("{prefix}anchor_key"),
        Value::from_t(upsert.key.anchor_key.as_str()),
    );
    vars.insert(
        format!("{prefix}weights"),
        Value::from_t(
            upsert
                .slot_weights
                .iter()
                .map(|value| Value::from_t(f64::from(*value)))
                .collect::<Vec<Value>>(),
        ),
    );
    vars.insert(
        format!("{prefix}momentum"),
        Value::from_t(
            upsert
                .momentum_vec
                .iter()
                .map(|value| Value::from_t(f64::from(*value)))
                .collect::<Vec<Value>>(),
        ),
    );
    vars.insert(
        format!("{prefix}momentum_acc"),
        Value::from_t(upsert.momentum_acc),
    );
    vars.insert(
        format!("{prefix}members"),
        Value::from_t(upsert.member_count),
    );
    vars.insert(format!("{prefix}mean"), Value::from_t(upsert.surprise_mean));
    vars.insert(format!("{prefix}m2"), Value::from_t(upsert.surprise_m2));
    let last_reflection = match upsert.last_reflection_at {
        Some(at) => {
            vars.insert(format!("{prefix}last_reflection"), Value::Datetime(at));
            format!("last_reflection_at = ${prefix}last_reflection, ")
        }
        None => String::new(),
    };

    Ok(format!(
        "project = ${prefix}project, scope = ${prefix}scope, \
         anchor_kind = ${prefix}anchor_kind, anchor_key = ${prefix}anchor_key, \
         slots = NONE, slot_weights = ${prefix}weights, \
         momentum_vec = ${prefix}momentum, momentum_acc = ${prefix}momentum_acc, \
         member_count = ${prefix}members, surprise_mean = ${prefix}mean, \
         surprise_m2 = ${prefix}m2, {last_reflection}last_event_at = time::now(), \
         updated_at = time::now()"
    ))
}

/// WQ-9 T3.3: deterministic record id of one `memory_cluster_slot` row.
pub fn slot_record_id(cluster_id: &str, index: usize) -> String {
    let key = ibis_db::ids::sanitize_id(cluster_id);
    let key = if key.is_empty() {
        "cluster".to_string()
    } else {
        key
    };
    ibis_db::ids::format_record_id(CLUSTER_SLOT_TABLE, &format!("{key}_{index}"))
}

/// The `memory_cluster_slot` UPSERT statements for one cluster write.
///
/// `dirty_slots = Some([i])` writes only the attended slot (the T3.3 fast
/// path); `None` writes every slot (creation/full state). Each row is one
/// `dim`-value vector (~768 f16), so the record rewrite stays in the
/// ~5 ms band instead of the ~600 ms flat `K×dim` rewrite.
fn slot_upsert_statements(
    upsert: &ClusterUpsert,
    dim: usize,
    prefix: &str,
    vars: &mut Vars,
) -> Result<Vec<String>> {
    if dim == 0 {
        return Err(SearchError::other(
            "memory cluster slots: dimension must be greater than zero",
        ));
    }
    if upsert.slots.is_empty() {
        return Ok(Vec::new());
    }
    let indices: Vec<usize> = match &upsert.dirty_slots {
        Some(indices) => {
            let mut seen = BTreeSet::new();
            let mut out = Vec::with_capacity(indices.len());
            for index in indices {
                if *index >= upsert.slots.len() {
                    return Err(SearchError::other(format!(
                        "memory cluster {}: dirty slot {index} is outside {} slots",
                        upsert.id,
                        upsert.slots.len()
                    )));
                }
                if seen.insert(*index) {
                    out.push(*index);
                }
            }
            out
        }
        None => (0..upsert.slots.len()).collect(),
    };
    let cluster = record_value(&upsert.id, Some(CLUSTER_TABLE))?;
    let mut statements = Vec::with_capacity(indices.len());
    for index in indices {
        let slot = &upsert.slots[index];
        if slot.len() != dim {
            return Err(SearchError::other(format!(
                "memory cluster {}: slot {index} has {} values, expected {dim}",
                upsert.id,
                slot.len()
            )));
        }
        if slot.iter().any(|value| !value.is_finite()) {
            return Err(SearchError::other(format!(
                "memory cluster {}: slot {index} carries a non-finite value",
                upsert.id
            )));
        }
        let weight = upsert.slot_weights.get(index).copied().unwrap_or(0.0);
        if !weight.is_finite() {
            return Err(SearchError::other(format!(
                "memory cluster {}: slot {index} weight must be finite",
                upsert.id
            )));
        }
        let id = slot_record_id(&upsert.id, index);
        vars.insert(format!("{prefix}cluster{index}"), cluster.clone());
        vars.insert(
            format!("{prefix}slot{index}"),
            Value::from_t(
                slot.iter()
                    .map(|value| Value::from_t(f64::from(*value)))
                    .collect::<Vec<Value>>(),
            ),
        );
        vars.insert(
            format!("{prefix}weight{index}"),
            Value::from_t(f64::from(weight)),
        );
        statements.push(format!(
            "UPSERT {id} SET cluster = ${prefix}cluster{index}, slot_index = {index}, \
             slot = ${prefix}slot{index}, weight = ${prefix}weight{index}, \
             updated_at = time::now();"
        ));
    }
    Ok(statements)
}

/// Builds the atomic cluster write: metadata CAS + per-slot rows in one
/// transaction. A `ClusterExpect::Version` CAS only writes the slot rows when
/// the metadata update applied (`IF array::len($applied) > 0`), so a losing
/// writer never overwrites the winner's slot with stale state.
fn cluster_write_batch(
    upsert: &ClusterUpsert,
    expect: &ClusterExpect,
    dim: usize,
) -> Result<(String, Vars)> {
    let mut vars = Vars::new();
    let clause = cluster_set_clause(upsert, dim, "", &mut vars)?;
    let slot_statements = slot_upsert_statements(upsert, dim, "", &mut vars)?;
    let mut batch = String::from("BEGIN TRANSACTION;\n");
    match expect {
        ClusterExpect::Any => {
            batch.push_str(&format!("UPSERT {} SET {clause};\n", upsert.id));
            for statement in &slot_statements {
                batch.push_str(statement);
                batch.push('\n');
            }
        }
        ClusterExpect::Version(version) => {
            vars.insert("expected".into(), Value::Datetime(*version));
            batch.push_str(&format!(
                "LET $applied = UPDATE {} SET {clause} WHERE updated_at = $expected RETURN AFTER;\n",
                upsert.id
            ));
            if !slot_statements.is_empty() {
                // A `THEN` body holds one statement unless it is wrapped in a
                // block. Two or more slots (the normal mixed-event path) must
                // use `THEN { … } END;`, otherwise SurrealDB 4.0 stops after
                // the first UPSERT with "expected if to end".
                batch.push_str("IF array::len($applied) > 0 THEN {\n");
                for statement in &slot_statements {
                    batch.push_str(statement);
                    batch.push('\n');
                }
                batch.push_str("} END;\n");
            }
        }
    }
    batch.push_str("COMMIT TRANSACTION;\n");
    match expect {
        ClusterExpect::Any => batch.push_str(&format!("SELECT * FROM {};", upsert.id)),
        ClusterExpect::Version(_) => batch.push_str("RETURN $applied;"),
    }
    Ok((batch, vars))
}

/// The complete statement (and its bound vars) of one cluster write (pure;
/// unit-test helper — production uses [`cluster_write_batch`]).
#[cfg(test)]
fn cluster_upsert_statement(
    upsert: &ClusterUpsert,
    expect: &ClusterExpect,
    dim: usize,
) -> Result<(String, Vars)> {
    let mut vars = Vars::new();
    let clause = cluster_set_clause(upsert, dim, "", &mut vars)?;
    let sql = match expect {
        ClusterExpect::Any => format!("UPSERT {} SET {clause};", upsert.id),
        ClusterExpect::Version(version) => {
            vars.insert("expected".into(), Value::Datetime(*version));
            format!(
                "UPDATE {} SET {clause} WHERE updated_at = $expected;",
                upsert.id
            )
        }
    };
    Ok((sql, vars))
}

// ---------------------------------------------------------------------------
// Synapse state
// ---------------------------------------------------------------------------

/// One tripartite synapse state as written by `T3.1`.
///
/// Absent members fall back to the DDL defaults (weight `1.0`, glial trace
/// `0.0`, count `1`), never to `NONE`: the columns are non-option floats/ints.
/// An absent `last_coactivated_at` means "this write is the activation": the
/// clause stamps `time::now()` instead of clearing the column.
fn synapse_set_clause(
    state: &SynapseState,
    last_decay_at: Option<Datetime>,
    prefix: &str,
    vars: &mut Vars,
) -> Result<String> {
    let weight = state
        .synaptic_weight
        .map(|value| value.0)
        .unwrap_or(DEFAULT_SYNAPTIC_WEIGHT);
    let glial = state
        .glial_trace
        .map(|value| value.0)
        .unwrap_or(DEFAULT_GLIAL_TRACE);
    let count = state
        .coactivation_count
        .map(|value| value.0)
        .unwrap_or(DEFAULT_COACTIVATION_COUNT);
    if !weight.is_finite() || !glial.is_finite() {
        return Err(SearchError::other(
            "synapse: weight and glial trace must be finite",
        ));
    }
    if count < 0 {
        return Err(SearchError::other(
            "synapse: coactivation_count must not be negative",
        ));
    }
    vars.insert(format!("{prefix}w"), Value::from_t(weight));
    vars.insert(format!("{prefix}g"), Value::from_t(glial));
    vars.insert(format!("{prefix}c"), Value::from_t(count));
    let at = match &state.last_coactivated_at {
        Some(at) => {
            vars.insert(format!("{prefix}at"), Value::Datetime(*at));
            format!("${prefix}at")
        }
        None => "time::now()".to_string(),
    };
    let session = match &state.last_session_key {
        Some(key) => {
            vars.insert(format!("{prefix}k"), Value::from_t(key.as_str()));
            format!("${prefix}k")
        }
        None => "NONE".to_string(),
    };
    let decay = match last_decay_at {
        Some(at) => {
            vars.insert(format!("{prefix}d"), Value::Datetime(at));
            format!("${prefix}d")
        }
        None => "time::now()".to_string(),
    };
    Ok(format!(
        "synaptic_weight = ${prefix}w, glial_trace = ${prefix}g, \
         coactivation_count = ${prefix}c, last_coactivated_at = {at}, \
         last_session_key = {session}, last_decay_at = {decay}"
    ))
}

/// Loads the synapse state of one `co_activated`/`derived_from` edge.
pub async fn load_synapse(exec: &dyn Executor, edge_id: &str) -> Result<Option<SynapseState>> {
    validate_edge_id(edge_id)?;
    let sql = format!(
        "SELECT synaptic_weight, glial_trace, coactivation_count, \
         last_coactivated_at, last_session_key FROM {edge_id};"
    );
    let outcome = exec.smart_query(&sql, Vars::new()).await?;
    let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
    let Some(row) = rows::object_rows(&rows_values).into_iter().next() else {
        return Ok(None);
    };
    Ok(Some(SynapseState {
        synaptic_weight: rows::numeric_float_opt(rows::field(row, "synaptic_weight")).map(F64),
        glial_trace: rows::numeric_float_opt(rows::field(row, "glial_trace")).map(F64),
        coactivation_count: rows::numeric_float_opt(rows::field(row, "coactivation_count"))
            .map(|value| I64(value as i64)),
        last_coactivated_at: match rows::field(row, "last_coactivated_at") {
            Value::Datetime(at) => Some(*at),
            _ => None,
        },
        last_session_key: match rows::field(row, "last_session_key") {
            Value::String(key) => Some(key.clone()),
            _ => None,
        },
    }))
}

/// Writes the full synapse state of one existing edge (single atomic
/// `UPDATE`; returns `false` when the edge does not exist).
///
/// The caller owns the glial/weight math (`T3.1`); this function only persists
/// the computed state and never invents a delta.
pub async fn update_synapse(
    exec: &dyn Executor,
    edge_id: &str,
    state: &SynapseState,
) -> Result<bool> {
    validate_edge_id(edge_id)?;
    let mut vars = Vars::new();
    let clause = synapse_set_clause(state, None, "", &mut vars)?;
    let sql = format!("UPDATE {edge_id} SET {clause};");
    let outcome = exec.smart_query(&sql, vars).await?;
    let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(!rows::object_rows(&rows_values).is_empty())
}

/// Idempotently writes one `co_activated` edge (spec §2.2.6):
/// `DELETE <id>; RELATE <from>->co_activated-><to> SET id = <id>, …` in one
/// transaction.
///
/// A second call for the same pair targets the same deterministic id, so the
/// edge count stays one and the state is the last one written.
pub async fn relate_co_activated(
    exec: &dyn Executor,
    from: &str,
    to: &str,
    state: &SynapseState,
) -> Result<String> {
    if table_of(from) != "memory" {
        return Err(SearchError::other(format!(
            "co_activated: in must be a memory record id, got {from:?}"
        )));
    }
    if !CO_ACTIVATED_TARGET_TABLES.contains(&table_of(to)) {
        return Err(SearchError::other(format!(
            "co_activated: out must be a memory|symbol|file_chunk|issue record id, got {to:?}"
        )));
    }
    validate_any_record_id(from)?;
    validate_any_record_id(to)?;
    let id = co_activated_edge_id(from, to);
    run_transient(exec, || {
        let mut vars = Vars::new();
        let clause = synapse_set_clause(state, None, "", &mut vars)?;
        let sql = format!(
            "BEGIN TRANSACTION;\nDELETE {id};\n\
             RELATE {from}->{CO_ACTIVATED_EDGE}->{to} SET id = {id}, {clause};\n\
             COMMIT TRANSACTION;"
        );
        Ok((sql, vars))
    })
    .await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// Buffer flush
// ---------------------------------------------------------------------------

/// One buffered memory access (§2.2.5; D5: no `session` table).
#[derive(Debug, Clone, PartialEq)]
pub struct AccessEvent {
    /// `memory:⟨…⟩` record id.
    pub memory: String,
    pub session_key: Option<String>,
    pub actor: Option<String>,
    /// `vector|lexical|context|expand|manual`.
    pub channel: String,
    pub query_hash: Option<String>,
    pub score: Option<f64>,
}

/// One buffered co-activation (§2.2.6).
#[derive(Debug, Clone, PartialEq)]
pub struct SynapseEvent {
    /// `memory:⟨…⟩` record id.
    pub from: String,
    /// `memory|symbol|file_chunk|issue` record id.
    pub to: String,
    /// Full next synapse state (the caller computes the glial boost).
    pub state: SynapseState,
    /// WQ-9 T3.5: the edge's weight-decay anchor from before the
    /// re-activation. Preserved across the `DELETE; RELATE` recreate so the
    /// next sweep still decays the interval since the previous sweep. `None`
    /// (new edge) starts the clock at `time::now()`.
    pub last_decay_at: Option<Datetime>,
}

/// One buffered flush: accesses, co-activations and one cluster state per
/// touched cluster (§2.3.2 anti write-amplification).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BufferBatch {
    pub accesses: Vec<AccessEvent>,
    pub synapses: Vec<SynapseEvent>,
    pub clusters: Vec<ClusterUpsert>,
}

impl BufferBatch {
    /// Total number of buffered entries.
    pub fn len(&self) -> usize {
        self.accesses.len() + self.synapses.len() + self.clusters.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What one flush wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlushReport {
    pub accesses: usize,
    pub synapses: usize,
    pub clusters: usize,
}

/// Builds the all-or-nothing flush batch (pure; unit-tested).
fn flush_statements(batch: &BufferBatch, dim: usize) -> Result<(String, Vars)> {
    if batch.len() > MAX_FLUSH_ENTRIES {
        return Err(SearchError::other(format!(
            "dynamics buffer flush: {} entries exceed the {MAX_FLUSH_ENTRIES}-entry batch bound",
            batch.len()
        )));
    }
    let mut vars = Vars::new();
    let mut sql = String::from("BEGIN TRANSACTION;\n");

    for (index, access) in batch.accesses.iter().enumerate() {
        if !ACCESS_CHANNELS.contains(&access.channel.as_str()) {
            return Err(SearchError::other(format!(
                "memory access: channel {:?} is not one of {ACCESS_CHANNELS:?}",
                access.channel
            )));
        }
        if let Some(score) = access.score {
            if !score.is_finite() {
                return Err(SearchError::other(
                    "memory access: score must be finite".to_string(),
                ));
            }
        }
        let memory = record_value(&access.memory, Some("memory"))?;
        vars.insert(format!("a{index}_m"), memory);
        vars.insert(
            format!("a{index}_s"),
            option_string_value(access.session_key.as_deref()),
        );
        vars.insert(
            format!("a{index}_ac"),
            option_string_value(access.actor.as_deref()),
        );
        vars.insert(
            format!("a{index}_ch"),
            Value::from_t(access.channel.as_str()),
        );
        vars.insert(
            format!("a{index}_qh"),
            option_string_value(access.query_hash.as_deref()),
        );
        vars.insert(
            format!("a{index}_sc"),
            match access.score {
                Some(score) => Value::from_t(score),
                None => Value::None,
            },
        );
        sql.push_str(&format!(
            "CREATE {MEMORY_ACCESS_TABLE} SET memory = $a{index}_m, \
             session_key = $a{index}_s, actor = $a{index}_ac, \
             channel = $a{index}_ch, query_hash = $a{index}_qh, \
             score = $a{index}_sc;\n"
        ));
    }

    for (index, edge) in batch.synapses.iter().enumerate() {
        if table_of(&edge.from) != "memory" {
            return Err(SearchError::other(format!(
                "co_activated: in must be a memory record id, got {:?}",
                edge.from
            )));
        }
        if !CO_ACTIVATED_TARGET_TABLES.contains(&table_of(&edge.to)) {
            return Err(SearchError::other(format!(
                "co_activated: out must be a memory|symbol|file_chunk|issue record id, got {:?}",
                edge.to
            )));
        }
        validate_any_record_id(&edge.from)?;
        validate_any_record_id(&edge.to)?;
        let id = co_activated_edge_id(&edge.from, &edge.to);
        let clause = synapse_set_clause(
            &edge.state,
            edge.last_decay_at,
            &format!("e{index}_"),
            &mut vars,
        )?;
        sql.push_str(&format!(
            "DELETE {id};\nRELATE {}->{CO_ACTIVATED_EDGE}->{} SET id = {id}, {clause};\n",
            edge.from, edge.to
        ));
    }

    for (index, cluster) in batch.clusters.iter().enumerate() {
        let clause = cluster_set_clause(cluster, dim, &format!("c{index}_"), &mut vars)?;
        sql.push_str(&format!("UPSERT {} SET {clause};\n", cluster.id));
        for statement in slot_upsert_statements(cluster, dim, &format!("c{index}_"), &mut vars)? {
            sql.push_str(&statement);
            sql.push('\n');
        }
    }

    sql.push_str("COMMIT TRANSACTION;");
    Ok((sql, vars))
}

fn option_string_value(value: Option<&str>) -> Value {
    match value {
        Some(value) => Value::from_t(value),
        None => Value::None,
    }
}

/// Flushes one buffer batch: every access, co-activation and cluster state
/// lands in **one** transaction, so the batch is all-or-nothing.
///
/// Validation happens before any SQL is sent (fail-closed: a hostile id, an
/// unknown channel or a dimension mismatch never reaches the server).
pub async fn flush_buffer_batch(
    exec: &dyn Executor,
    dim: usize,
    batch: &BufferBatch,
) -> Result<FlushReport> {
    if batch.is_empty() {
        return Ok(FlushReport::default());
    }
    run_transient(exec, || flush_statements(batch, dim)).await?;
    Ok(FlushReport {
        accesses: batch.accesses.len(),
        synapses: batch.synapses.len(),
        clusters: batch.clusters.len(),
    })
}

// ---------------------------------------------------------------------------
// Spreading activation
// ---------------------------------------------------------------------------

/// One epistemic edge prefetched for spreading activation (§2.3.6).
///
/// `id`, `from` and `to` are the plain `table:key` renderings (no angle
/// brackets); compare them with [`plain_record_id`] on the caller's ids.
#[derive(Debug, Clone, PartialEq)]
pub struct SpreadingEdge {
    pub id: String,
    /// `co_activated` or `derived_from`.
    pub kind: &'static str,
    pub from: String,
    pub to: String,
    pub synaptic_weight: f64,
    pub glial_trace: f64,
}

/// Loads the `co_activated` + `derived_from` edges whose `in` endpoint is one
/// of `candidates` and whose `out` endpoint is one of `active` (one bounded
/// query pair, spec §2.3.6).
///
/// The query is keyed on the indexed `in` column (typed record values). When
/// **every** `active` id binds as a typed record (the common window: memories,
/// symbols, issues) the `out` filter also rides the query, so only the matching
/// rows cross the wire; a window that carries an array record id
/// (`file_chunk:[…]`) cannot bind those, so the `out ∈ active` test falls back
/// to Rust for the whole window. Self-edges (`from == to`) are always dropped,
/// and the result is capped at [`MAX_SPREADING_EDGES`]. Weight thresholds
/// belong to the retrieval math (`T3.2`), not to this read.
pub async fn load_edges_for_spreading(
    exec: &dyn Executor,
    candidates: &[String],
    active: &[String],
) -> Result<Vec<SpreadingEdge>> {
    if candidates.is_empty() || active.is_empty() {
        return Ok(Vec::new());
    }
    let active_plain: BTreeSet<String> = active
        .iter()
        .map(|id| plain_record_id(id))
        .filter(|id| !id.is_empty())
        .collect();
    if active_plain.is_empty() {
        return Ok(Vec::new());
    }
    let mut active_records = Vec::with_capacity(active.len());
    let mut bind_active = true;
    for id in active {
        if !ibis_db::ids::is_safe_record_id(id) {
            return Err(SearchError::other(format!(
                "dynamics repository: unsafe record id {id:?}"
            )));
        }
        match record_value(id, None) {
            Ok(value) => active_records.push(value),
            Err(_) => {
                // Array record id: keep the Rust filter for the whole window.
                bind_active = false;
                break;
            }
        }
    }
    let mut seen_candidates = BTreeSet::new();
    let mut candidate_values = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let value = record_value(candidate, Some("memory"))?;
        if let Value::RecordId(record) = &value {
            if !seen_candidates.insert(ibis_db::ids::record_id_to_plain(record)) {
                continue;
            }
        }
        candidate_values.push(value);
    }
    if candidate_values.is_empty() {
        return Ok(Vec::new());
    }

    let mut vars = Vars::new();
    vars.insert("candidates".into(), Value::from_t(candidate_values));
    let out_filter = if bind_active {
        vars.insert("active".into(), Value::from_t(active_records));
        " AND out IN $active"
    } else {
        ""
    };
    let sql = format!(
        "SELECT id, in, out, synaptic_weight, glial_trace FROM {CO_ACTIVATED_EDGE} \
         WHERE in IN $candidates{out_filter} LIMIT {MAX_SPREADING_EDGES};\n\
         SELECT id, in, out, synaptic_weight, glial_trace FROM {DERIVED_FROM_EDGE} \
         WHERE in IN $candidates{out_filter} LIMIT {MAX_SPREADING_EDGES};"
    );
    let outcome = exec.smart_query(&sql, vars).await?;
    let statements = outcome.statements();
    let mut edges = Vec::new();
    for (index, kind) in [(0usize, CO_ACTIVATED_EDGE), (1, DERIVED_FROM_EDGE)] {
        let Some(value) = statements.get(index) else {
            continue;
        };
        for row in rows::row_maps(value) {
            let from = rows::record_id(rows::field(row, "in"));
            let to = rows::record_id(rows::field(row, "out"));
            if from.is_empty() || to.is_empty() {
                continue;
            }
            if from == to || !active_plain.contains(&plain_record_id(&to)) {
                continue;
            }
            edges.push(SpreadingEdge {
                id: rows::record_id(rows::field(row, "id")),
                kind,
                from,
                to,
                synaptic_weight: rows::numeric_float_opt(rows::field(row, "synaptic_weight"))
                    .unwrap_or(DEFAULT_SYNAPTIC_WEIGHT),
                glial_trace: rows::numeric_float_opt(rows::field(row, "glial_trace"))
                    .unwrap_or(DEFAULT_GLIAL_TRACE),
            });
        }
    }
    edges.truncate(MAX_SPREADING_EDGES);
    Ok(edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_db::value::I64;

    fn key() -> ClusterKey {
        ClusterKey::new("ibis", "team", "memory", "memory:ibis:team:src:fact")
            .with_repo_id("repo:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩")
    }

    fn cluster_upsert(dim: usize) -> ClusterUpsert {
        let mut upsert = ClusterUpsert::new(key());
        upsert.slots = vec![vec![0.1; dim], vec![0.2; dim]];
        upsert.slot_weights = vec![1.0, 0.5];
        upsert.momentum_vec = vec![0.05; dim];
        upsert.momentum_acc = 0.25;
        upsert.member_count = 3;
        upsert.surprise_mean = 0.4;
        upsert.surprise_m2 = 0.12;
        upsert
    }

    #[test]
    fn cluster_record_id_is_deterministic_and_safe() {
        let first = cluster_record_id("memory:ibis:team:src:fact");
        let second = cluster_record_id("memory:ibis:team:src:fact");
        assert_eq!(first, second, "same key → same id");
        assert_ne!(first, cluster_record_id("memory:ibis:team:src:gotcha"));
        assert!(first.starts_with("memory_cluster:"));
        let hex = first
            .strip_prefix("memory_cluster:⟨")
            .and_then(|rest| rest.strip_suffix('⟩'))
            .expect("wrapped id");
        assert_eq!(hex.len(), ID_HEX_LEN);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(ibis_db::ids::is_safe_record_id(&first));
    }

    #[test]
    fn co_activated_edge_id_is_deterministic_and_order_sensitive() {
        let forward = co_activated_edge_id("memory:a", "memory:b");
        assert_eq!(forward, co_activated_edge_id("memory:a", "memory:b"));
        assert_ne!(forward, co_activated_edge_id("memory:b", "memory:a"));
        assert!(forward.starts_with("co_activated:"));
        assert!(ibis_db::ids::is_safe_record_id(&forward));
        // A different target table is a different edge, never a collision.
        assert_ne!(forward, co_activated_edge_id("memory:a", "symbol:b"));
    }

    #[test]
    fn plain_record_id_normalizes_wrapped_and_plain_forms() {
        assert_eq!(plain_record_id("memory:⟨mem_1⟩"), "memory:mem_1");
        assert_eq!(plain_record_id("memory:mem_1"), "memory:mem_1");
        assert_eq!(plain_record_id("memory:`mem_1`"), "memory:mem_1");
        assert_eq!(
            plain_record_id("file_chunk:[repo:⟨r⟩, 'src/a.rs', 1]"),
            "file_chunk:[repo:⟨r⟩, 'src/a.rs', 1]"
        );
    }

    #[test]
    fn cluster_statement_binds_content_and_interpolates_only_the_id() {
        let upsert = cluster_upsert(8);
        let (sql, vars) = cluster_upsert_statement(&upsert, &ClusterExpect::Any, 8).expect("sql");
        assert!(sql.starts_with(&format!("UPSERT {} SET ", upsert.id)));
        assert!(sql.contains("slots = NONE"), "{sql}");
        assert!(!sql.contains("$slots"), "{sql}");
        assert!(sql.contains("updated_at = time::now()"));
        // The only literal identifiers are the record id and the SQL keywords.
        assert!(!sql.contains("memory:ibis:team:src:fact"), "{sql}");
        assert!(!sql.contains("0.1"), "slot values must be bound: {sql}");
        assert_eq!(
            vars.get("anchor_key").and_then(|v| v.as_string()).cloned(),
            Some("memory:ibis:team:src:fact".to_string())
        );
        let mut slot_vars = Vars::new();
        let statements =
            slot_upsert_statements(&upsert, 8, "", &mut slot_vars).expect("slot statements");
        assert_eq!(statements.len(), 2);
        let Value::Array(slot) = slot_vars.get("slot0").expect("slot0") else {
            panic!("slot0 must bind as an array");
        };
        assert_eq!(slot.len(), 8, "one slot row is dim long");
    }

    #[test]
    fn cluster_statement_carries_the_cas_version() {
        use std::str::FromStr;
        let upsert = cluster_upsert(4);
        let version = Datetime::from_str("2026-11-17T10:00:00.123456789Z").expect("datetime");
        let (sql, vars) =
            cluster_upsert_statement(&upsert, &ClusterExpect::Version(version), 4).expect("sql");
        assert!(sql.starts_with(&format!("UPDATE {} SET ", upsert.id)));
        assert!(sql.ends_with("WHERE updated_at = $expected;"));
        assert!(matches!(vars.get("expected"), Some(Value::Datetime(_))));
    }

    /// SurrealDB 4.0's `IF … THEN` body accepts one statement unless it is
    /// wrapped in a block; the mixed-event path writes one UPSERT per slot, so
    /// the batch must use `THEN { … } END;` (regression: two slots failed with
    /// "Unexpected token UPSERT, expected if to end").
    #[test]
    fn cluster_write_batch_wraps_multiple_slot_rows_in_a_block() {
        use std::str::FromStr;
        let upsert = cluster_upsert(8);
        let version = Datetime::from_str("2026-11-17T10:00:00.123456789Z").expect("datetime");
        let (sql, _) =
            cluster_write_batch(&upsert, &ClusterExpect::Version(version), 8).expect("batch");
        assert!(sql.contains("IF array::len($applied) > 0 THEN {"), "{sql}");
        assert!(sql.contains("} END;"), "{sql}");
        assert_eq!(
            sql.matches("UPSERT memory_cluster_slot:").count(),
            2,
            "{sql}"
        );
        assert!(sql.contains("COMMIT TRANSACTION;"), "{sql}");
    }

    #[test]
    fn cluster_statement_rejects_dimension_and_range_violations() {
        let mut upsert = cluster_upsert(8);
        upsert.slots = vec![vec![0.1; 7]];
        upsert.slot_weights = vec![1.0];
        assert!(
            slot_upsert_statements(&upsert, 8, "", &mut Vars::new()).is_err(),
            "slot length must equal dim"
        );

        let mut upsert = cluster_upsert(8);
        upsert.momentum_vec = vec![0.1; 3];
        assert!(
            cluster_upsert_statement(&upsert, &ClusterExpect::Any, 8).is_err(),
            "momentum_vec must be dim long"
        );

        let mut upsert = cluster_upsert(8);
        upsert.slot_weights = vec![1.0];
        assert!(
            cluster_upsert_statement(&upsert, &ClusterExpect::Any, 8).is_err(),
            "weights must be K long"
        );

        let mut upsert = cluster_upsert(8);
        upsert.slots[0][0] = f32::NAN;
        assert!(slot_upsert_statements(&upsert, 8, "", &mut Vars::new()).is_err());

        let mut upsert = cluster_upsert(8);
        upsert.surprise_mean = f64::INFINITY;
        assert!(cluster_upsert_statement(&upsert, &ClusterExpect::Any, 8).is_err());

        let mut upsert = cluster_upsert(8);
        upsert.member_count = -1;
        assert!(cluster_upsert_statement(&upsert, &ClusterExpect::Any, 8).is_err());

        let upsert = cluster_upsert(0);
        assert!(
            slot_upsert_statements(&upsert, 0, "", &mut Vars::new()).is_err(),
            "dim 0 is unusable"
        );
    }

    #[test]
    fn cluster_statement_rejects_unsafe_and_foreign_ids() {
        let mut upsert = cluster_upsert(4);
        upsert.id = "memory_cluster:x; DELETE memory;".to_string();
        assert!(cluster_upsert_statement(&upsert, &ClusterExpect::Any, 4).is_err());

        let mut upsert = cluster_upsert(4);
        upsert.id = "memory:⟨mem_1⟩".to_string();
        assert!(
            cluster_upsert_statement(&upsert, &ClusterExpect::Any, 4).is_err(),
            "only memory_cluster ids are accepted"
        );

        let mut upsert = cluster_upsert(4);
        upsert.key.scope = String::new();
        assert!(cluster_upsert_statement(&upsert, &ClusterExpect::Any, 4).is_err());
    }

    #[test]
    fn cluster_state_round_trips_through_the_upsert_payload() {
        let mut state = ClusterState::new(&key().record_id(), &key());
        state.slots = vec![vec![0.5; 4]];
        state.slot_weights = vec![1.0];
        state.momentum_vec = vec![0.25; 4];
        state.member_count = 2;
        let upsert = state.to_upsert().expect("payload");
        assert_eq!(upsert.id, state.id);
        assert_eq!(upsert.key, key());
        assert_eq!(upsert.slots, state.slots);
        assert_eq!(upsert.member_count, 2);
        assert_eq!(upsert.slots.len(), 1);
    }

    #[test]
    fn synapse_clause_mirrors_the_ddl_defaults() {
        let mut vars = Vars::new();
        let clause =
            synapse_set_clause(&SynapseState::default(), None, "", &mut vars).expect("clause");
        assert!(clause.contains("synaptic_weight = $w"));
        assert!(clause.contains("last_coactivated_at = time::now()"));
        assert!(clause.contains("last_session_key = NONE"));
        assert_eq!(
            vars.get("w").and_then(|v| v.as_f64()).copied(),
            Some(DEFAULT_SYNAPTIC_WEIGHT)
        );
        assert_eq!(
            vars.get("c").and_then(|v| v.as_i64()).copied(),
            Some(DEFAULT_COACTIVATION_COUNT)
        );

        // Explicit values bind; a session key never rides the SQL text.
        let state = SynapseState {
            synaptic_weight: Some(F64(1.4)),
            glial_trace: Some(F64(0.3)),
            coactivation_count: Some(I64(7)),
            last_coactivated_at: None,
            last_session_key: Some("session'); DELETE memory; --".to_string()),
        };
        let mut vars = Vars::new();
        let clause = synapse_set_clause(&state, None, "e0_", &mut vars).expect("clause");
        assert!(clause.contains("last_session_key = $e0_k"));
        assert!(!clause.contains("DELETE memory"), "{clause}");
        assert_eq!(
            vars.get("e0_k").and_then(|v| v.as_string()).cloned(),
            Some("session'); DELETE memory; --".to_string())
        );

        // Non-finite and negative values are refused.
        let bad = SynapseState {
            synaptic_weight: Some(F64(f64::NAN)),
            ..Default::default()
        };
        assert!(synapse_set_clause(&bad, None, "", &mut Vars::new()).is_err());
        let bad = SynapseState {
            coactivation_count: Some(I64(-1)),
            ..Default::default()
        };
        assert!(synapse_set_clause(&bad, None, "", &mut Vars::new()).is_err());
    }

    #[test]
    fn flush_statements_bind_every_content_value() {
        let batch = BufferBatch {
            accesses: vec![AccessEvent {
                memory: "memory:⟨mem_1⟩".to_string(),
                session_key: Some("s1".to_string()),
                actor: Some("alice".to_string()),
                channel: "vector".to_string(),
                query_hash: Some("sha256:abc".to_string()),
                score: Some(0.75),
            }],
            synapses: vec![SynapseEvent {
                from: "memory:⟨mem_1⟩".to_string(),
                to: "memory:⟨mem_2⟩".to_string(),
                state: SynapseState {
                    synaptic_weight: Some(F64(1.2)),
                    glial_trace: Some(F64(0.25)),
                    coactivation_count: Some(I64(2)),
                    last_coactivated_at: None,
                    last_session_key: Some("s1".to_string()),
                },
                last_decay_at: None,
            }],
            clusters: vec![cluster_upsert(4)],
        };
        let (sql, vars) = flush_statements(&batch, 4).expect("flush sql");
        assert!(sql.starts_with("BEGIN TRANSACTION;\n"));
        assert!(sql.ends_with("COMMIT TRANSACTION;"));
        assert!(sql.contains("CREATE memory_access SET memory = $a0_m"));
        assert!(sql.contains("DELETE co_activated:"));
        assert!(sql.contains(
            "RELATE memory:⟨mem_1⟩->co_activated->memory:⟨mem_2⟩ SET id = co_activated:"
        ));
        assert!(sql.contains("UPSERT memory_cluster:"));
        assert!(!sql.contains("sha256:abc"), "query_hash must bind: {sql}");
        assert!(!sql.contains("alice"), "actor must bind: {sql}");
        assert_eq!(
            vars.get("a0_ch").and_then(|v| v.as_string()).cloned(),
            Some("vector".to_string())
        );
        assert_eq!(
            vars.get("a0_sc").and_then(|v| v.as_f64()).copied(),
            Some(0.75)
        );
        assert_eq!(
            vars.get("e0_w").and_then(|v| v.as_f64()).copied(),
            Some(1.2)
        );
        assert_eq!(
            vars.get("e0_k").and_then(|v| v.as_string()).cloned(),
            Some("s1".to_string())
        );
    }

    #[test]
    fn flush_statements_fail_closed_before_any_sql() {
        let mut batch = BufferBatch::default();
        batch.accesses.push(AccessEvent {
            memory: "memory:⟨mem_1⟩".to_string(),
            session_key: None,
            actor: None,
            channel: "telepathy".to_string(),
            query_hash: None,
            score: None,
        });
        assert!(flush_statements(&batch, 4).is_err(), "unknown channel");

        let mut batch = BufferBatch::default();
        batch.accesses.push(AccessEvent {
            memory: "symbol:⟨x⟩".to_string(),
            session_key: None,
            actor: None,
            channel: "vector".to_string(),
            query_hash: None,
            score: None,
        });
        assert!(
            flush_statements(&batch, 4).is_err(),
            "access must target memory"
        );

        let mut batch = BufferBatch::default();
        batch.accesses.push(AccessEvent {
            memory: "memory:⟨x⟩; DELETE memory;".to_string(),
            session_key: None,
            actor: None,
            channel: "vector".to_string(),
            query_hash: None,
            score: None,
        });
        assert!(flush_statements(&batch, 4).is_err(), "hostile id");

        let mut batch = BufferBatch::default();
        batch.synapses.push(SynapseEvent {
            from: "memory:⟨a⟩".to_string(),
            to: "repo:⟨r⟩".to_string(),
            state: SynapseState::default(),
            last_decay_at: None,
        });
        assert!(
            flush_statements(&batch, 4).is_err(),
            "out table not allowed"
        );

        let mut batch = BufferBatch::default();
        batch.clusters.push(cluster_upsert(8));
        assert!(
            flush_statements(&batch, 4).is_err(),
            "cluster dim mismatch is refused"
        );

        let mut batch = BufferBatch::default();
        for index in 0..=MAX_FLUSH_ENTRIES {
            batch.accesses.push(AccessEvent {
                memory: format!("memory:⟨mem_{index}⟩"),
                session_key: None,
                actor: None,
                channel: "vector".to_string(),
                query_hash: None,
                score: None,
            });
        }
        assert!(flush_statements(&batch, 4).is_err(), "batch bound");
    }

    #[test]
    fn record_value_rejects_array_ids_and_foreign_tables() {
        assert!(record_value("memory:⟨mem_1⟩", Some("memory")).is_ok());
        assert!(record_value("symbol:⟨x⟩", Some("memory")).is_err());
        assert!(record_value("file_chunk:[repo:⟨r⟩, 'a.rs', 1]", Some("memory")).is_err());
        assert!(record_value("memory:x'; DELETE memory; --", Some("memory")).is_err());
    }

    #[test]
    fn empty_batch_is_a_noop_report() {
        let batch = BufferBatch::default();
        assert!(batch.is_empty());
        assert_eq!(batch.len(), 0);
        assert_eq!(
            FlushReport::default(),
            FlushReport {
                accesses: 0,
                synapses: 0,
                clusters: 0
            }
        );
    }
}
