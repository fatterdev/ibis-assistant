//! Typed row structs per table.
//!
//! Field names are the Surreal column names; numeric fields go through the
//! quirk-tolerant [`crate::value::F64`] / [`crate::value::I64`] codecs (Q1) and
//! embeddings through [`crate::value::Embedding`] (Q12). `Option<…>` fields
//! accept both absent keys and explicit `NONE` (Q2).
//!
//! `source_file` is **schemaless** on the server (DDL defines indexes only), so
//! its field list follows what the writers actually persist (code ingest writes
//! the full shape; git ingest writes path-only rows) — all its fields are optional.

use crate::value::{Embedding, F64, I64};
use surrealdb::types::{Datetime, Kind, RecordId, SurrealValue, Value};

/// `memory.kind` (DDL ASSERT domain, default `fact`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, SurrealValue, serde::Serialize, serde::Deserialize,
)]
#[surreal(untagged, rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Decision,
    Fix,
    Constraint,
    Rule,
    Gotcha,
    Design,
    Fact,
    WorkingState,
    Observation,
    Reasoning,
}

/// `memory.status` (default `current`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, SurrealValue, serde::Serialize, serde::Deserialize,
)]
#[surreal(untagged, rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Current,
    Superseded,
    Archived,
    Stale,
}

/// `memory.visibility`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, SurrealValue, serde::Serialize, serde::Deserialize,
)]
#[surreal(untagged, rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Team,
    Personal,
}

/// `memory.store` — source-of-truth marker (git claims vs surreal rows).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, SurrealValue, serde::Serialize, serde::Deserialize,
)]
#[surreal(untagged, rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Store {
    Git,
    Surreal,
}

/// `memory.memory_tier` / `reasoning.memory_tier` (WQ-9 D7).
///
/// The column is a plain `string` (not a Surreal `DEFINE TYPE`) so the rollout
/// can add tiers without a migration; legacy rows default to `medium`.
/// [`MemoryTier::parse`] never fails: unknown or empty values fall back to
/// [`MemoryTier::Medium`] (same tolerance as `FusionMode`/`RerankMode`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MemoryTier {
    Fast,
    #[default]
    Medium,
    Slow,
}

impl MemoryTier {
    /// Parses the stored string; unknown/empty values fall back to `medium`.
    pub fn parse(value: &str) -> MemoryTier {
        match value.trim().to_lowercase().as_str() {
            "fast" => MemoryTier::Fast,
            "slow" => MemoryTier::Slow,
            _ => MemoryTier::Medium,
        }
    }

    /// Stable lowercase name used in the database and in payloads.
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryTier::Fast => "fast",
            MemoryTier::Medium => "medium",
            MemoryTier::Slow => "slow",
        }
    }
}

impl SurrealValue for MemoryTier {
    fn kind_of() -> Kind {
        Kind::String
    }

    fn is_value(value: &Value) -> bool {
        matches!(value, Value::String(_))
    }

    fn into_value(self) -> Value {
        Value::String(self.as_str().to_string())
    }

    /// Decodes the stored string; an unknown tier is data, not a hard error, so
    /// it falls back to `medium` instead of failing the whole row.
    fn from_value(value: Value) -> Result<Self, surrealdb::types::Error> {
        match value {
            Value::String(s) => Ok(MemoryTier::parse(&s)),
            other => Err(surrealdb::types::Error::internal(format!(
                "expected a memory tier string, got {}",
                other.kind()
            ))),
        }
    }
}

/// `batch_status` domain shared by `commit`, `file_chunk`, `commit_chunk`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, SurrealValue, serde::Serialize, serde::Deserialize,
)]
#[surreal(untagged, rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum BatchStatus {
    Pending,
    Completed,
    Failed,
}

/// `memory.provenance` — the object AND every member are `option<…>`; legacy
/// rows may lack the object entirely and writers may set only some members
/// (roundtrip fixtures cover absent and partial shapes).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct Provenance {
    pub agent: Option<String>,
    pub session: Option<String>,
    pub tool: Option<String>,
    pub imported_from: Option<String>,
    pub source_hash: Option<String>,
    pub source_path: Option<String>,
    pub introduced_in_commit: Option<RecordId>,
    pub invalidated_at_commit: Option<RecordId>,
    pub dirty: Option<bool>,
    pub worktree_hash: Option<String>,
    pub promote_on_commit: Option<bool>,
    pub orphan_oid: Option<String>,
}

/// The `memory` row (the critical row).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct MemoryRow {
    pub id: RecordId,
    pub kind: MemoryKind,
    pub title: Option<String>,
    pub content: String,
    pub status: MemoryStatus,
    pub confidence: Option<F64>,
    pub visibility: Visibility,
    pub owner: Option<String>,
    pub tags: Option<Vec<String>>,
    pub branch: Option<String>,
    pub project: Option<RecordId>,
    pub valid_from: Option<Datetime>,
    pub valid_until: Option<Datetime>,
    pub created_at: Datetime,
    pub updated_at: Datetime,
    pub store: Option<Store>,
    pub policy_applied: Option<String>,
    /// Export dedup marker (surfaced by `SELECT provenance.source_hash AS source_hash`).
    pub source_hash: Option<String>,
    /// Query-time score — never persisted, decoded when projected by search.
    pub score: Option<F64>,
    pub introduced_in_oid: Option<String>,
    pub invalidated_at_oid: Option<String>,
    pub provenance: Option<Provenance>,
    pub embedding: Option<Embedding>,
    /// WQ-9: `memory_tier` (DDL default `medium`; absent on legacy projections).
    pub memory_tier: Option<MemoryTier>,
}

/// The `memory_cluster` row (WQ-9): one multi-slot associative fast-weight
/// state per semantic cluster.
///
/// `slots` is the **flat** `K × dim` array (`option<array<f16>>` in the DDL —
/// the 4.0 type system does not guarantee `array<array<f16>>`). Use
/// [`MemoryClusterRow::slot_count`] or the `ibis-search` dynamics codec to
/// split it; `dim` is always the boot's effective embedding dimension, never
/// the legacy 768 constant.
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct MemoryClusterRow {
    pub id: RecordId,
    pub project: Option<RecordId>,
    pub scope: Option<String>,
    pub anchor_kind: Option<String>,
    pub anchor_key: Option<String>,
    pub slots: Option<Embedding>,
    pub slot_weights: Option<Vec<F64>>,
    pub momentum_vec: Option<Embedding>,
    pub momentum_acc: Option<F64>,
    pub member_count: Option<I64>,
    pub surprise_mean: Option<F64>,
    pub surprise_m2: Option<F64>,
    pub last_event_at: Option<Datetime>,
    pub last_reflection_at: Option<Datetime>,
    pub reflection_cooldown_secs: Option<I64>,
    pub created_at: Option<Datetime>,
    pub updated_at: Option<Datetime>,
}

impl MemoryClusterRow {
    /// Number of allocated slots, derived from the flat array length and `dim`.
    /// `None` when the cluster has no slot state yet or the flat length is not a
    /// multiple of `dim` (the codec surfaces the mismatch as an error).
    pub fn slot_count(&self, dim: usize) -> Option<usize> {
        let flat = self.slots.as_ref()?;
        if dim == 0 || !flat.0.len().is_multiple_of(dim) {
            return None;
        }
        Some(flat.0.len() / dim)
    }
}

/// One row of the `memory_cluster_slot` fallback (WQ-9 T3.3): a single slot
/// vector plus its weight. The record id is deterministic
/// (`memory_cluster_slot:<sanitize(cluster)>_<index>`), so a replayed flush
/// upserts the same row instead of appending.
#[derive(Debug, Clone, PartialEq, SurrealValue)]
pub struct MemoryClusterSlotRow {
    pub cluster: Option<RecordId>,
    pub slot_index: Option<I64>,
    pub slot: Option<Embedding>,
    pub weight: Option<F64>,
    pub updated_at: Option<Datetime>,
}

/// State of a tripartite (glial) synapse edge (WQ-9 §2.2.6).
///
/// The same five fields live on `derived_from` and `co_activated`; [`Default`]
/// mirrors the DDL defaults for computation before the first write.
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct SynapseState {
    pub synaptic_weight: Option<F64>,
    pub glial_trace: Option<F64>,
    pub coactivation_count: Option<I64>,
    pub last_coactivated_at: Option<Datetime>,
    pub last_session_key: Option<String>,
}

impl Default for SynapseState {
    fn default() -> Self {
        SynapseState {
            synaptic_weight: Some(F64(1.0)),
            glial_trace: Some(F64(0.0)),
            coactivation_count: Some(I64(1)),
            last_coactivated_at: None,
            last_session_key: None,
        }
    }
}

/// The `memory_access` row (WQ-9 D5): one access event.
///
/// There is **no** `session` table: `session_key` is the optional session
/// identity used to count distinct sessions in Rust.
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct MemoryAccessRow {
    pub id: RecordId,
    pub memory: Option<RecordId>,
    pub session_key: Option<String>,
    pub actor: Option<String>,
    pub channel: Option<String>,
    pub query_hash: Option<String>,
    pub score: Option<F64>,
    pub accessed_at: Option<Datetime>,
}

/// The `runtime` row (WQ-10 T2.1): one registered runtime peer.
///
/// `started_at` is the boot time (DDL default) and `last_seen` the heartbeat
/// liveness signal; both are database times, never the local clock.
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct RuntimePeerRow {
    pub id: RecordId,
    pub host: Option<String>,
    pub pid: Option<I64>,
    pub version: Option<String>,
    pub roles: Option<Vec<String>>,
    pub capabilities: Option<Vec<String>>,
    pub started_at: Option<Datetime>,
    pub last_seen: Option<Datetime>,
}

/// The `commit` row (`hash` UNIQUE; `repo` links `record<repo>`; `date` is a
/// typed datetime — D17 R7).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct CommitRow {
    pub id: RecordId,
    pub hash: String,
    pub date: Option<Datetime>,
    pub message: Option<String>,
    pub repo: Option<RecordId>,
    pub batch_status: Option<BatchStatus>,
    pub batch_error: Option<String>,
}

/// The `source_file` row — **schemaless**: field list follows the writers
/// (code ingest: full shape; git ingest: path-only rows; ID
/// `<repo>_<relpath>_<sha256>`).
/// One symbol's structural fingerprint (WQ-9 T2.1): the stable hashes the
/// structural surprise diff compares. `signature_hash` covers the declaration
/// line; `body_hash` covers the remaining lines; `start_line` detects pure
/// line movement (`format`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SymbolFingerprint {
    pub kind: String,
    pub name: String,
    pub signature_hash: String,
    pub body_hash: String,
    pub start_line: u32,
}

/// File-level structural fingerprint (WQ-9 T2.1). Imports are empty until an
/// imports extractor lands; the channel is part of the contract so the diff
/// does not need a schema change later.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StructuralFingerprint {
    pub symbols: Vec<SymbolFingerprint>,
    pub imports: Vec<String>,
    pub call_edges: Vec<String>,
}

impl StructuralFingerprint {
    /// A file is anchored when it carries at least one structural signal.
    /// Empty/fallback-only files are skipped by the cluster resolver.
    pub fn is_anchored(&self) -> bool {
        !self.symbols.is_empty() || !self.imports.is_empty() || !self.call_edges.is_empty()
    }

    /// Stable SHA-256 of the canonical (sorted, deduped) fingerprint. Used as
    /// `source_file.anchor_hash` so a later task can compare a memory's
    /// recorded anchor with the file's current structure without re-reading
    /// the AST.
    pub fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        use std::fmt::Write as _;

        let mut symbols = self.symbols.clone();
        symbols.sort_by(|a, b| {
            (&a.name, &a.kind, a.start_line).cmp(&(&b.name, &b.kind, b.start_line))
        });
        symbols.dedup();
        let mut imports = self.imports.clone();
        imports.sort();
        imports.dedup();
        let mut calls = self.call_edges.clone();
        calls.sort();
        calls.dedup();

        let mut canonical = String::new();
        for symbol in &symbols {
            let _ = writeln!(
                canonical,
                "s|{}|{}|{}|{}|{}",
                symbol.kind,
                symbol.name,
                symbol.signature_hash,
                symbol.body_hash,
                symbol.start_line
            );
        }
        for import in &imports {
            let _ = writeln!(canonical, "i|{import}");
        }
        for call in &calls {
            let _ = writeln!(canonical, "c|{call}");
        }

        let digest = Sha256::digest(canonical.as_bytes());
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }
}

#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct SourceFileRow {
    pub id: RecordId,
    pub path: Option<String>,
    pub rel_path: Option<String>,
    pub hash: Option<String>,
    /// WQ-9 T2.1: stable digest of the file's `StructuralFingerprint`.
    pub anchor_hash: Option<String>,
    pub is_head: Option<bool>,
    /// Written by code ingest (there is no `repo` record field on this table).
    pub repo_name: Option<String>,
    pub updated_at: Option<Datetime>,
}

/// The `file_chunk` row (`file` links `record<source_file>`; HNSW `vector_embedding`).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct FileChunkRow {
    pub id: RecordId,
    pub file: Option<RecordId>,
    pub hash: Option<String>,
    pub content: Option<String>,
    pub symbol_name: Option<String>,
    pub kind: Option<String>,
    pub start_line: Option<I64>,
    pub end_line: Option<I64>,
    pub embedding: Option<Embedding>,
    pub batch_status: Option<BatchStatus>,
    pub batch_id: Option<String>,
}

/// The `commit_chunk` row (`commit_hash` links the commit; `commit_date` string).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct CommitChunkRow {
    pub id: RecordId,
    pub content: Option<String>,
    pub embedding: Option<Embedding>,
    pub batch_status: Option<BatchStatus>,
    pub batch_id: Option<String>,
    pub commit_hash: Option<String>,
    pub commit_date: Option<String>,
}

/// The `error_type` row (category+stack SHA-256 key; `hidden` marks superseded
/// templates; embeddings behind `error_embedding`; `created_at` typed datetime).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct ErrorTypeRow {
    pub id: RecordId,
    pub hash: Option<String>,
    pub category: Option<String>,
    pub stack_trace: Option<String>,
    pub severity: Option<I64>,
    pub template: Option<String>,
    pub created_at: Option<Datetime>,
    pub hidden: Option<bool>,
    pub embedding: Option<Embedding>,
}

/// The `log_file` row (`offset` is the tail-resume cursor; `project` links
/// `record<project>` via the `has_log` edge).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct LogFileRow {
    pub id: RecordId,
    pub path: Option<String>,
    pub project: Option<RecordId>,
    pub offset: Option<I64>,
}

/// The `log_processed_file` row (content SHA-256 UNIQUE, remote-poll dedup;
/// `processed_at` typed datetime).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct LogProcessedFileRow {
    pub id: RecordId,
    pub path: Option<String>,
    pub hash: Option<String>,
    pub processed_at: Option<Datetime>,
}

/// The `issue` row (provider-agnostic ticketing; `external_key` UNIQUE per
/// provider; numeric redmine record IDs stay unwrapped, Q5).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct IssueRow {
    pub id: RecordId,
    pub provider: Option<String>,
    pub external_id: Option<String>,
    pub external_key: Option<String>,
    pub project_key: Option<String>,
    pub subject: Option<String>,
    pub description: Option<String>,
    pub status: Option<String>,
    #[surreal(rename = "type")]
    #[serde(rename = "type")]
    pub issue_type: Option<String>,
    pub updated_on: Option<String>,
    pub url: Option<String>,
}

/// The `git_credential` row (`target` UNIQUE; whole-content upsert via `$cred`).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct GitCredentialRow {
    pub id: RecordId,
    pub target: Option<String>,
    pub provider: Option<String>,
    pub auth_type: Option<String>,
    pub token: Option<String>,
    pub username: Option<String>,
    pub ssh_private_key: Option<String>,
}

/// The `key_usage` row — per-key daily counters (`id = key_usage:<hash8>_<yyyymmdd>`).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct KeyUsageRow {
    pub id: RecordId,
    pub requests: Option<I64>,
    pub owner: Option<String>,
    pub date: Option<Datetime>,
    pub last_updated: Option<Datetime>,
}

/// The `workstream` row (`status = 'active'` feeds session hints).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct WorkstreamRow {
    pub id: RecordId,
    pub name: Option<String>,
    pub status: Option<String>,
}

/// The `migration` row - only `migration:current` exists (see [`crate::migrate`]).
#[derive(Debug, Clone, PartialEq, SurrealValue, serde::Serialize, serde::Deserialize)]
pub struct MigrationRow {
    pub id: RecordId,
    pub version: Option<I64>,
    pub applied_at: Option<Datetime>,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use surrealdb::types::Object;

    use super::*;

    fn obj(pairs: Vec<(&str, Value)>) -> Value {
        let mut object = Object::new();
        for (key, value) in pairs {
            object.insert(key.to_string(), value);
        }
        Value::Object(object)
    }

    fn dt(value: &str) -> Value {
        Value::Datetime(Datetime::from_str(value).expect("datetime fixture"))
    }

    fn decode<T: SurrealValue>(value: Value) -> T {
        T::from_value(value).expect("decode fixture")
    }

    /// The minimal `memory` row shape (required fields only).
    fn memory_row_value(extra: Vec<(&str, Value)>) -> Value {
        let mut pairs = vec![
            ("id", Value::RecordId(RecordId::new("memory", "m1"))),
            ("kind", Value::String("fact".into())),
            ("content", Value::String("content".into())),
            ("status", Value::String("current".into())),
            ("visibility", Value::String("team".into())),
            ("created_at", dt("2026-11-17T00:00:00Z")),
            ("updated_at", dt("2026-11-17T00:00:00Z")),
        ];
        pairs.extend(extra);
        obj(pairs)
    }

    #[test]
    fn memory_tier_parse_falls_back_to_medium() {
        assert_eq!(MemoryTier::parse("fast"), MemoryTier::Fast);
        assert_eq!(MemoryTier::parse(" SLOW "), MemoryTier::Slow);
        assert_eq!(MemoryTier::parse("medium"), MemoryTier::Medium);
        assert_eq!(MemoryTier::parse("banana"), MemoryTier::Medium);
        assert_eq!(MemoryTier::parse(""), MemoryTier::Medium);
        assert_eq!(MemoryTier::default(), MemoryTier::Medium);
        assert_eq!(MemoryTier::Fast.as_str(), "fast");
        assert_eq!(MemoryTier::Medium.as_str(), "medium");
        assert_eq!(MemoryTier::Slow.as_str(), "slow");
    }

    #[test]
    fn memory_tier_surreal_value_roundtrip() {
        for tier in [MemoryTier::Fast, MemoryTier::Medium, MemoryTier::Slow] {
            let value = tier.into_value();
            assert_eq!(MemoryTier::from_value(value).unwrap(), tier);
        }
        // Unknown stored values are data, not a row-breaking error.
        assert_eq!(
            MemoryTier::from_value(Value::String("banana".into())).unwrap(),
            MemoryTier::Medium
        );
        assert!(MemoryTier::from_value(Value::from_t(3i64)).is_err());
    }

    #[test]
    fn memory_row_decodes_memory_tier_and_legacy_rows_stay_none() {
        let row: MemoryRow = decode(memory_row_value(vec![(
            "memory_tier",
            Value::String("slow".into()),
        )]));
        assert_eq!(row.memory_tier, Some(MemoryTier::Slow));

        let unknown: MemoryRow = decode(memory_row_value(vec![(
            "memory_tier",
            Value::String("banana".into()),
        )]));
        assert_eq!(unknown.memory_tier, Some(MemoryTier::Medium));

        let legacy: MemoryRow = decode(memory_row_value(Vec::new()));
        assert_eq!(legacy.memory_tier, None);
    }

    #[test]
    fn memory_cluster_row_roundtrip() {
        let row: MemoryClusterRow = decode(obj(vec![
            ("id", Value::RecordId(RecordId::new("memory_cluster", "c1"))),
            ("project", Value::RecordId(RecordId::new("repo", "ibis"))),
            ("scope", Value::String("team".into())),
            ("anchor_kind", Value::String("memory".into())),
            (
                "anchor_key",
                Value::String("memory:ibis:team:src:fact".into()),
            ),
            (
                "slots",
                Value::from_t(vec![
                    Value::from_t(0.1f64),
                    Value::from_t(0.2f64),
                    Value::from_t(0.3f64),
                    Value::from_t(0.4f64),
                ]),
            ),
            (
                "slot_weights",
                Value::from_t(vec![Value::from_t(0.6f64), Value::from_t(0.4f64)]),
            ),
            (
                "momentum_vec",
                Value::from_t(vec![Value::from_t(0.5f64), Value::from_t(-0.5f64)]),
            ),
            ("momentum_acc", Value::from_t(0.3f64)),
            ("member_count", Value::from_t(4i64)),
            ("surprise_mean", Value::from_t(0.2f64)),
            ("surprise_m2", Value::from_t(0.08f64)),
            ("last_event_at", dt("2026-11-17T00:00:00Z")),
            ("last_reflection_at", dt("2026-11-17T00:05:00Z")),
            ("reflection_cooldown_secs", Value::from_t(600i64)),
            ("created_at", dt("2026-11-17T00:00:00Z")),
            ("updated_at", dt("2026-11-17T00:10:00Z")),
        ]));

        assert_eq!(row.scope.as_deref(), Some("team"));
        assert_eq!(row.member_count, Some(I64(4)));
        assert_eq!(row.slot_weights.as_ref().map(Vec::len), Some(2));
        assert_eq!(row.slots, Some(Embedding(vec![0.1, 0.2, 0.3, 0.4])));
        assert_eq!(row.momentum_vec, Some(Embedding(vec![0.5, -0.5])));
        assert_eq!(row.slot_count(2), Some(2));
        assert_eq!(row.slot_count(0), None);
        assert_eq!(
            row.slot_count(3),
            None,
            "flat length must be a multiple of dim"
        );

        let empty: MemoryClusterRow = decode(obj(vec![(
            "id",
            Value::RecordId(RecordId::new("memory_cluster", "c2")),
        )]));
        assert_eq!(empty.slots, None);
        assert_eq!(empty.slot_count(768), None);
    }

    #[test]
    fn synapse_state_roundtrip_and_defaults() {
        let state: SynapseState = decode(obj(vec![
            ("synaptic_weight", Value::from_t(1.4f64)),
            ("glial_trace", Value::from_t(0.25f64)),
            ("coactivation_count", Value::from_t(3i64)),
            ("last_coactivated_at", dt("2026-11-17T00:00:00Z")),
            ("last_session_key", Value::String("session-1".into())),
        ]));
        assert_eq!(state.synaptic_weight, Some(F64(1.4)));
        assert_eq!(state.glial_trace, Some(F64(0.25)));
        assert_eq!(state.coactivation_count, Some(I64(3)));
        assert_eq!(state.last_session_key.as_deref(), Some("session-1"));

        let absent: SynapseState = decode(obj(Vec::new()));
        assert_eq!(absent.synaptic_weight, None);

        let defaults = SynapseState::default();
        assert_eq!(defaults.synaptic_weight, Some(F64(1.0)));
        assert_eq!(defaults.glial_trace, Some(F64(0.0)));
        assert_eq!(defaults.coactivation_count, Some(I64(1)));
        assert_eq!(defaults.last_coactivated_at, None);
    }

    #[test]
    fn memory_access_row_roundtrip() {
        let row: MemoryAccessRow = decode(obj(vec![
            ("id", Value::RecordId(RecordId::new("memory_access", "a1"))),
            ("memory", Value::RecordId(RecordId::new("memory", "m1"))),
            ("session_key", Value::String("session-1".into())),
            ("actor", Value::String("agent".into())),
            ("channel", Value::String("vector".into())),
            ("query_hash", Value::String("sha256:abc".into())),
            ("score", Value::from_t(0.82f64)),
            ("accessed_at", dt("2026-11-17T00:00:00Z")),
        ]));
        assert_eq!(row.channel.as_deref(), Some("vector"));
        assert_eq!(row.score, Some(F64(0.82)));
        assert_eq!(row.session_key.as_deref(), Some("session-1"));
        assert!(row.accessed_at.is_some());

        let minimal: MemoryAccessRow = decode(obj(vec![
            ("id", Value::RecordId(RecordId::new("memory_access", "a2"))),
            ("channel", Value::String("manual".into())),
        ]));
        assert_eq!(minimal.memory, None);
        assert_eq!(minimal.session_key, None);
        assert_eq!(minimal.score, None);
    }
}
