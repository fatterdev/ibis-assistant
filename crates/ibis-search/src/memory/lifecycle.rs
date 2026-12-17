//! Memory lifecycle: supersession, dirty-anchor
//! promotion, and stale refresh driven by provenance source hashes.

use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use ibis_db::value::{Object, ToSql, Value};
use ibis_decide::{decide, DecisionOutcome, DecisionPolicy};

use crate::error::{Result, SearchError};
use crate::memory::dynamics::surprise::{resolve_cluster_key, ClusterEvent, ClusterHints};
use crate::rows;
use crate::search::SearchService;

use structural_domain::{
    structural_facts, StructuralAction, StructuralConclusion, StructuralDomain, StructuralRecorder,
    StructuralTaskEnvelope,
};

/// Bounds the per-candidate commit scan for promotion.
pub(crate) const PROMOTE_SCAN_LIMIT: usize = 50;

/// Maximum memory ids per structural-invalidation statement (WQ-9 T3.4:
/// batched reads/writes, never one statement per memory).
pub const STRUCTURAL_BATCH_SIZE: usize = 200;

/// Outcome of one structural-invalidation pass. Every count is bounded by the
/// candidate set (the log line is deliberately a small fixed set of numbers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StructuralInvalidationReport {
    /// Current memories with at least one `derived_from -> source_file` edge
    /// and a stored `anchor_hash`.
    pub scanned: usize,
    /// Memories whose stored structural anchor no longer matches the source
    /// (or whose body hash moved while the anchor stayed put).
    pub changed: usize,
    /// Memories whose source file no longer exists.
    pub deleted: usize,
    /// Previously `changed`/`deleted` memories whose source matches again.
    pub restored: usize,
    /// `memory_reflect` tasks created by this pass.
    pub reflection_queued: usize,
    pub elapsed_ms: u128,
}

/// One decoded `source_file` snapshot used for the comparison.
#[derive(Debug, Clone)]
struct StructuralSource {
    anchor: String,
    hash: String,
    path: String,
    rel_path: String,
}

/// One current memory with its source edges, decoded from the batch query.
struct StructuralCandidate {
    memory_id: String,
    stored_anchor: String,
    structural_state: String,
    tier: String,
    pinned: bool,
    kind: String,
    visibility: String,
    owner: String,
    momentum_acc: f64,
    stored_source_hash: String,
    stored_source_path: String,
    sources: Vec<Value>,
}

/// The classified outcome for one memory (signature is the stronger signal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StructuralVerdict {
    Valid,
    ChangedSignature,
    ChangedBody,
    Deleted,
    Unknown,
}

/// One reflection task target. The cluster id is resolved from the memory's
/// project/scope/kind/path, matching the T2.4 ingest hook's key.
#[derive(Debug, Clone)]
struct StructuralReflection {
    memory_id: String,
    kind: String,
    visibility: String,
    owner: String,
    source_path: String,
    momentum_acc: f64,
    deleted: bool,
}

/// `lookupCurrentFileHashByPath: returns the HEAD content hash for a
/// path. Prefers `is_head = true` rows written by code ingest; falls back to
/// the newest `updated_at` row. Both path values bind as `$path` (F-002);
/// the table is `source_file` (the canonical post-migration name).
pub(crate) async fn lookup_current_file_hash_by_path(
    service: &SearchService,
    path: &str,
) -> Result<(String, bool)> {
    let db = service.require_db()?;
    let sql_head = "SELECT hash FROM source_file WHERE (path = $path OR rel_path = $path) AND is_head = true ORDER BY id LIMIT 1;";
    let mut vars = ibis_db::executor::Vars::new();
    vars.insert("path".into(), ibis_db::value::Value::from_t(path));
    let outcome = db
        .smart_query(sql_head, vars.clone())
        .await
        .map_err(|e| SearchError::other(format!("lookup source_file head hash for {path}: {e}")))?;
    if let Some(rows_values) = rows::normalize_rows(&outcome) {
        for row in rows::object_rows(&rows_values) {
            let h = rows::scalar_string(rows::field(row, "hash"))
                .trim()
                .to_string();
            if !h.is_empty() {
                return Ok((h, true));
            }
        }
    }
    let sql_recent =
        "SELECT hash FROM source_file WHERE path = $path OR rel_path = $path ORDER BY updated_at DESC LIMIT 1;";
    let outcome = db
        .smart_query(sql_recent, vars)
        .await
        .map_err(|e| SearchError::other(format!("lookup source_file hash for {path}: {e}")))?;
    if let Some(rows_values) = rows::normalize_rows(&outcome) {
        for row in rows::object_rows(&rows_values) {
            let h = rows::scalar_string(rows::field(row, "hash"))
                .trim()
                .to_string();
            if !h.is_empty() {
                return Ok((h, true));
            }
        }
    }
    Ok((String::new(), false))
}

impl SearchService {
    /// `SupersedeMemory: records that newID replaces oldID and retires
    /// the old memory.
    pub async fn supersede_memory(&self, old_id: &str, new_id: &str) -> Result<()> {
        self.supersede_memory_for_repo(old_id, new_id, "").await
    }

    /// `SupersedeMemoryForRepo: additionally binds the git axis when a
    /// working repo is supplied (the world-state spec): old row X := HEAD,
    /// new row I := HEAD only when the tip is clean.
    pub async fn supersede_memory_for_repo(
        &self,
        old_id: &str,
        new_id: &str,
        repo_path: &str,
    ) -> Result<()> {
        if self.db.is_none() {
            return Err(SearchError::DatabaseNotConnected);
        }
        super::validate_memory_id(old_id)
            .map_err(|e| SearchError::other(format!("invalid old memory id: {e}")))?;
        super::validate_memory_id(new_id)
            .map_err(|e| SearchError::other(format!("invalid new memory id: {e}")))?;
        if old_id == new_id {
            return Err(SearchError::other("a memory cannot supersede itself"));
        }

        let mut head_oid = String::new();
        if !repo_path.is_empty() {
            if let Some(anchors) = &self.git_anchors {
                if let Ok(h) = anchors.rev_parse_head(repo_path).await {
                    head_oid = h.trim().to_string();
                }
            }
        }
        let old_set = if head_oid.is_empty() {
            "status = 'superseded', updated_at = time::now()".to_string()
        } else {
            format!(
                "status = 'superseded', invalidated_at_oid = '{head_oid}', provenance.invalidated_at_commit = {}, updated_at = time::now()",
                ibis_db::ids::format_record_id("commit", &head_oid)
            )
        };
        let mut new_update = String::new();
        if !head_oid.is_empty() {
            if let Some(anchors) = &self.git_anchors {
                if let Ok(true) = anchors.is_clean(repo_path).await {
                    new_update = format!(
                        "UPDATE {new_id} SET introduced_in_oid = '{head_oid}', provenance.introduced_in_commit = {}, updated_at = time::now();",
                        ibis_db::ids::format_record_id("commit", &head_oid)
                    );
                }
            }
        }

        let mut query = format!(
            "BEGIN TRANSACTION;\nUPDATE {old_id} SET {old_set};\nRELATE {new_id}->supersedes->{old_id};\n"
        );
        if !new_update.is_empty() {
            query.push_str(&new_update);
            query.push('\n');
        }
        query.push_str("COMMIT TRANSACTION;");
        let db = self.require_db()?;
        db.execute(&query)
            .await
            .map_err(|e| SearchError::other(format!("supersede memory: {e}")))?;
        Ok(())
    }

    /// `MarkStaleWhenSourceChanged: marks a current memory stale when its
    /// recorded provenance hash no longer matches the current source hash.
    pub async fn mark_stale_when_source_changed(
        &self,
        memory_id: &str,
        source_hash: &str,
        current_hash: &str,
    ) -> Result<bool> {
        if self.db.is_none() {
            return Err(SearchError::DatabaseNotConnected);
        }
        super::validate_memory_id(memory_id)?;
        let source_hash = source_hash.trim();
        let current_hash = current_hash.trim();
        if source_hash.is_empty() || current_hash.is_empty() || source_hash == current_hash {
            return Ok(false);
        }
        let db = self.require_db()?;
        let sql = format!(
            "UPDATE {memory_id} SET status = 'stale', updated_at = time::now() WHERE status = 'current';"
        );
        db.execute(&sql)
            .await
            .map_err(|e| SearchError::other(format!("mark memory stale: {e}")))?;
        Ok(true)
    }

    /// `RefreshStaleMemories: marks current memories stale when the HEAD
    /// source_file for their provenance path has a different content hash
    /// than provenance.source_hash, or when that path no longer exists at
    /// HEAD. Pinned and `slow` rows are never marked (spec §4.2).
    pub async fn refresh_stale_memories(&self) -> Result<usize> {
        self.refresh_stale_memories_for_repo("").await
    }

    /// `RefreshStaleMemoriesForRepo: behaves like
    /// [`SearchService::refresh_stale_memories`] and binds the git axis on
    /// every stale mark when a working repo is supplied (X(m) := HEAD).
    pub async fn refresh_stale_memories_for_repo(&self, repo_path: &str) -> Result<usize> {
        if self.db.is_none() {
            return Err(SearchError::DatabaseNotConnected);
        }
        let db = self.require_db()?;

        let mut head_oid = String::new();
        if !repo_path.is_empty() {
            if let Some(anchors) = &self.git_anchors {
                if let Ok(h) = anchors.rev_parse_head(repo_path).await {
                    head_oid = h.trim().to_string();
                }
            }
        }

        struct Candidate {
            memory_id: String,
            source_hash: String,
            path: String,
            pinned: bool,
            tier: String,
        }
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut seen_memory = std::collections::HashSet::new();

        // Primary: durable provenance.source_path (survives deleted
        // edges/records). A structurally `changed` memory is a penalty, not
        // amnesia: the structural pass owns it, so the hash pass must not
        // downgrade it to `stale`.
        let path_sql = "SELECT id AS memory_id, provenance.source_hash AS source_hash, provenance.source_path AS path, pinned, memory_tier FROM memory WHERE status = 'current' AND provenance.source_hash != NONE AND provenance.source_path != NONE AND (structural_state = NONE OR structural_state != 'changed');";
        let outcome = db
            .execute(path_sql)
            .await
            .map_err(|e| SearchError::other(format!("query memory provenance paths: {e}")))?;
        if let Some(rows_values) = rows::normalize_rows(&outcome) {
            for row in rows::object_rows(&rows_values) {
                let memory_id = rows::record_id(rows::field(row, "memory_id"));
                if super::validate_memory_id(&memory_id).is_err() {
                    continue;
                }
                let path = rows::scalar_string(rows::field(row, "path"))
                    .trim()
                    .to_string();
                let source_hash = rows::scalar_string(rows::field(row, "source_hash"))
                    .trim()
                    .to_string();
                if path.is_empty() || source_hash.is_empty() {
                    continue;
                }
                candidates.push(Candidate {
                    memory_id: memory_id.clone(),
                    source_hash,
                    path,
                    pinned: matches!(
                        rows::field(row, "pinned"),
                        ibis_db::value::Value::Bool(true)
                    ),
                    tier: rows::scalar_string(rows::field(row, "memory_tier")),
                });
                seen_memory.insert(memory_id);
            }
        }

        // Fallback: derived_from → source_file, but only when source_path is
        // unset OR the edge path matches provenance.source_path (avoids
        // multi-edge false stale). Structurally `changed` rows are skipped for
        // the same reason as the primary query.
        let edge_sql = "SELECT in AS memory_id, out AS source_id, in.provenance.source_hash AS source_hash, in.provenance.source_path AS source_path, in.pinned AS pinned, in.memory_tier AS memory_tier, out.path AS path, out.rel_path AS rel_path FROM derived_from WHERE in.status = 'current' AND in.provenance.source_hash != NONE AND (in.structural_state = NONE OR in.structural_state != 'changed');";
        let outcome = db
            .execute(edge_sql)
            .await
            .map_err(|e| SearchError::other(format!("query memory source hashes: {e}")))?;
        if let Some(rows_values) = rows::normalize_rows(&outcome) {
            for row in rows::object_rows(&rows_values) {
                let source_id = rows::record_id(rows::field(row, "source_id"));
                if !source_id.starts_with("source_file:") {
                    continue;
                }
                let memory_id = rows::record_id(rows::field(row, "memory_id"));
                if super::validate_memory_id(&memory_id).is_err()
                    || seen_memory.contains(&memory_id)
                {
                    continue;
                }
                let source_hash = rows::scalar_string(rows::field(row, "source_hash"))
                    .trim()
                    .to_string();
                if source_hash.is_empty() {
                    continue;
                }
                let mut edge_path = rows::scalar_string(rows::field(row, "path"))
                    .trim()
                    .to_string();
                if edge_path.is_empty() {
                    edge_path = rows::scalar_string(rows::field(row, "rel_path"))
                        .trim()
                        .to_string();
                }
                if edge_path.is_empty() {
                    continue;
                }
                let source_path = rows::scalar_string(rows::field(row, "source_path"))
                    .trim()
                    .to_string();
                if !source_path.is_empty() && source_path != edge_path {
                    continue;
                }
                candidates.push(Candidate {
                    memory_id: memory_id.clone(),
                    source_hash,
                    path: edge_path,
                    pinned: matches!(
                        rows::field(row, "pinned"),
                        ibis_db::value::Value::Bool(true)
                    ),
                    tier: rows::scalar_string(rows::field(row, "memory_tier")),
                });
                seen_memory.insert(memory_id);
            }
        }

        let mut stale_count = 0;
        let mut marked = std::collections::HashSet::new();
        for candidate in &candidates {
            if marked.contains(&candidate.memory_id) {
                continue;
            }
            // WQ-9 spec §4.2: pinned and slow rows never go stale, even when
            // their source hash moved. T3.4 applies the same guard.
            if candidate.pinned || candidate.tier.trim().eq_ignore_ascii_case("slow") {
                continue;
            }
            let (current_hash, found) =
                match lookup_current_file_hash_by_path(self, &candidate.path).await {
                    Ok(v) => v,
                    Err(e) => return Err(e),
                };
            if !found {
                // Path gone from HEAD → memory is stale.
                let sql = stale_mark_statement(&candidate.memory_id, &head_oid);
                db.execute(&sql).await.map_err(|e| {
                    SearchError::other(format!("mark memory stale for missing path: {e}"))
                })?;
                marked.insert(candidate.memory_id.clone());
                stale_count += 1;
                continue;
            }
            if candidate.source_hash != current_hash {
                let sql = stale_mark_statement(&candidate.memory_id, &head_oid);
                db.execute(&sql)
                    .await
                    .map_err(|e| SearchError::other(format!("mark memory stale: {e}")))?;
                marked.insert(candidate.memory_id.clone());
                stale_count += 1;
            }
        }
        Ok(stale_count)
    }

    /// `RefreshStructuralMemoriesForRepo: WQ-9 T3.4 memory-side structural
    /// invalidation.
    ///
    /// For every **current** memory with a stored `anchor_hash` and a
    /// `derived_from` edge to a `source_file`, compare the stored structural
    /// anchor (and the provenance content hash as the body-level fallback)
    /// against the current source row. The whole candidate set is read in
    /// bounded batch queries (edges, path fallback, source snapshots), then
    /// updated in bounded batches:
    ///
    /// - a different structural anchor is a **signature** change (the stronger
    ///   signal): `structural_state = 'changed'` plus a `memory_reflect` task;
    /// - a different content hash with the same anchor is a **body** change:
    ///   `structural_state = 'changed'`, no reflection task;
    /// - a missing source row is a **deletion**: `structural_state = 'deleted'`
    ///   and `status = 'stale'` unless the memory is pinned or `slow` (those
    ///   keep their status and only carry the state);
    /// - a source that matches again restores `structural_state = 'valid'`
    ///   (the status is left alone: rescue-on-access owns that transition).
    ///
    /// Unknown/absent anchors are a no-op, and the pass is idempotent: a
    /// memory already in the target state is skipped, so a second run with the
    /// same source input creates neither a second state write nor a second
    /// reflection task. The materialized `relevance_weight` is deliberately
    /// untouched; the existing `structural_multiplier` in the decay math
    /// applies the penalty from `structural_state`.
    pub async fn refresh_structural_memories_for_repo(
        &self,
        repo_path: &str,
        project_name: &str,
    ) -> Result<StructuralInvalidationReport> {
        let started = Instant::now();
        if self.db.is_none() {
            return Err(SearchError::DatabaseNotConnected);
        }
        let db = self.require_db()?;

        let mut head_oid = String::new();
        if !repo_path.is_empty() {
            if let Some(anchors) = &self.git_anchors {
                if let Ok(h) = anchors.rev_parse_head(repo_path).await {
                    head_oid = h.trim().to_string();
                }
            }
        }

        // One bounded edge read: every current memory that carries a stored
        // anchor and at least one derived_from edge. `out` stays a raw record
        // value (source_file ids use array keys, so a string binding would
        // never match `id IN $ids`).
        let candidate_sql = "SELECT in AS memory_id, in.anchor_hash AS stored_anchor, \
             in.structural_state AS structural_state, in.memory_tier AS memory_tier, \
             in.pinned AS pinned, in.kind AS kind, in.visibility AS visibility, \
             in.owner AS owner, in.momentum_acc AS momentum_acc, \
             in.provenance.source_hash AS stored_source_hash, \
             in.provenance.source_path AS stored_source_path, out AS source_id \
             FROM derived_from WHERE in.status = 'current' AND in.anchor_hash != NONE;";
        let outcome = db
            .smart_query(candidate_sql, ibis_db::executor::Vars::new())
            .await
            .map_err(|e| SearchError::other(format!("query structural candidates: {e}")))?;
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();

        let mut candidates: BTreeMap<String, StructuralCandidate> = BTreeMap::new();
        for row in rows::object_rows(&rows_values) {
            let memory_id = rows::record_id(rows::field(row, "memory_id"));
            if super::validate_memory_id(&memory_id).is_err() {
                continue;
            }
            let stored_anchor = rows::scalar_string(rows::field(row, "stored_anchor"))
                .trim()
                .to_string();
            if stored_anchor.is_empty() {
                continue;
            }
            let source_id = rows::field(row, "source_id").clone();
            let source_key = record_key(&source_id);
            if !source_key.starts_with("source_file:") {
                continue;
            }
            let candidate =
                candidates
                    .entry(memory_id.clone())
                    .or_insert_with(|| StructuralCandidate {
                        memory_id: memory_id.clone(),
                        stored_anchor,
                        structural_state: rows::scalar_string(rows::field(row, "structural_state")),
                        tier: rows::scalar_string(rows::field(row, "memory_tier")),
                        pinned: matches!(
                            rows::field(row, "pinned"),
                            ibis_db::value::Value::Bool(true)
                        ),
                        kind: rows::scalar_string(rows::field(row, "kind")),
                        visibility: rows::scalar_string(rows::field(row, "visibility")),
                        owner: rows::scalar_string(rows::field(row, "owner")),
                        momentum_acc: rows::numeric_float(rows::field(row, "momentum_acc")),
                        stored_source_hash: rows::scalar_string(rows::field(
                            row,
                            "stored_source_hash",
                        ))
                        .trim()
                        .to_string(),
                        stored_source_path: rows::scalar_string(rows::field(
                            row,
                            "stored_source_path",
                        ))
                        .trim()
                        .to_string(),
                        sources: Vec::new(),
                    });
            if !candidate
                .sources
                .iter()
                .any(|existing| record_key(existing) == source_key)
            {
                candidate.sources.push(source_id);
            }
        }

        // Fallback: a deleted `source_file` also removes its graph edge (the
        // live 4.0 behavior), so current memories that no longer have a
        // `derived_from -> source_file` edge are resolved by their durable
        // provenance path. This keeps deletion detection working without an
        // N+1 read: one batch query for the memories, one for the paths.
        let fallback_sql = "SELECT id AS memory_id, anchor_hash AS stored_anchor, \
             structural_state AS structural_state, memory_tier AS memory_tier, \
             pinned AS pinned, kind AS kind, visibility AS visibility, \
             owner AS owner, momentum_acc AS momentum_acc, \
             provenance.source_hash AS stored_source_hash, \
             provenance.source_path AS stored_source_path \
             FROM memory WHERE status = 'current' AND anchor_hash != NONE \
             AND provenance.source_path != NONE \
             AND array::len(->derived_from->source_file) = 0;";
        let outcome = db
            .smart_query(fallback_sql, ibis_db::executor::Vars::new())
            .await
            .map_err(|e| SearchError::other(format!("query structural path fallback: {e}")))?;
        for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
            let memory_id = rows::record_id(rows::field(row, "memory_id"));
            if super::validate_memory_id(&memory_id).is_err() || candidates.contains_key(&memory_id)
            {
                continue;
            }
            let stored_anchor = rows::scalar_string(rows::field(row, "stored_anchor"))
                .trim()
                .to_string();
            let stored_source_path = rows::scalar_string(rows::field(row, "stored_source_path"))
                .trim()
                .to_string();
            if stored_anchor.is_empty() || stored_source_path.is_empty() {
                continue;
            }
            candidates.insert(
                memory_id.clone(),
                StructuralCandidate {
                    memory_id,
                    stored_anchor,
                    structural_state: rows::scalar_string(rows::field(row, "structural_state")),
                    tier: rows::scalar_string(rows::field(row, "memory_tier")),
                    pinned: matches!(
                        rows::field(row, "pinned"),
                        ibis_db::value::Value::Bool(true)
                    ),
                    kind: rows::scalar_string(rows::field(row, "kind")),
                    visibility: rows::scalar_string(rows::field(row, "visibility")),
                    owner: rows::scalar_string(rows::field(row, "owner")),
                    momentum_acc: rows::numeric_float(rows::field(row, "momentum_acc")),
                    stored_source_hash: rows::scalar_string(rows::field(row, "stored_source_hash"))
                        .trim()
                        .to_string(),
                    stored_source_path,
                    sources: Vec::new(),
                },
            );
        }

        let mut report = StructuralInvalidationReport {
            scanned: candidates.len(),
            ..Default::default()
        };
        if candidates.is_empty() {
            report.elapsed_ms = started.elapsed().as_millis();
            log_structural_report(&report);
            return Ok(report);
        }

        // One bounded source read for every distinct edge target.
        let mut source_values: Vec<Value> = Vec::new();
        let mut seen_sources = HashSet::new();
        for candidate in candidates.values() {
            for source in &candidate.sources {
                if seen_sources.insert(record_key(source)) {
                    source_values.push(source.clone());
                }
            }
        }
        let mut sources: BTreeMap<String, StructuralSource> = BTreeMap::new();
        if !source_values.is_empty() {
            let mut vars = ibis_db::executor::Vars::new();
            vars.insert("ids".into(), Value::from_t(source_values));
            let outcome = db
                .smart_query(
                    "SELECT id, anchor_hash, hash, path, rel_path FROM source_file WHERE id IN $ids;",
                    vars,
                )
                .await
                .map_err(|e| SearchError::other(format!("query structural sources: {e}")))?;
            for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
                let id_value = rows::field(row, "id").clone();
                let key = record_key(&id_value);
                if key.is_empty() {
                    continue;
                }
                let mut path = rows::scalar_string(rows::field(row, "path"))
                    .trim()
                    .to_string();
                let rel_path = rows::scalar_string(rows::field(row, "rel_path"))
                    .trim()
                    .to_string();
                if path.is_empty() {
                    path = rel_path.clone();
                }
                sources.insert(
                    key,
                    StructuralSource {
                        anchor: rows::scalar_string(rows::field(row, "anchor_hash"))
                            .trim()
                            .to_string(),
                        hash: rows::scalar_string(rows::field(row, "hash"))
                            .trim()
                            .to_string(),
                        path,
                        rel_path,
                    },
                );
            }
        }

        // Fallback path lookup (one batch, only for memories whose edge was
        // removed with the source record).
        let mut fallback_paths: Vec<Value> = Vec::new();
        let mut seen_paths = HashSet::new();
        for candidate in candidates.values() {
            if candidate.sources.is_empty()
                && !candidate.stored_source_path.is_empty()
                && seen_paths.insert(candidate.stored_source_path.clone())
            {
                fallback_paths.push(Value::from_t(candidate.stored_source_path.as_str()));
            }
        }
        let mut sources_by_path: BTreeMap<String, StructuralSource> = BTreeMap::new();
        if !fallback_paths.is_empty() {
            let mut vars = ibis_db::executor::Vars::new();
            vars.insert("paths".into(), Value::from_t(fallback_paths));
            let outcome = db
                .smart_query(
                    "SELECT id, anchor_hash, hash, path, rel_path FROM source_file \
                     WHERE path IN $paths OR rel_path IN $paths;",
                    vars,
                )
                .await
                .map_err(|e| SearchError::other(format!("query structural source paths: {e}")))?;
            for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
                let path = rows::scalar_string(rows::field(row, "path"))
                    .trim()
                    .to_string();
                let rel_path = rows::scalar_string(rows::field(row, "rel_path"))
                    .trim()
                    .to_string();
                let snapshot = StructuralSource {
                    anchor: rows::scalar_string(rows::field(row, "anchor_hash"))
                        .trim()
                        .to_string(),
                    hash: rows::scalar_string(rows::field(row, "hash"))
                        .trim()
                        .to_string(),
                    path: if path.is_empty() {
                        rel_path.clone()
                    } else {
                        path.clone()
                    },
                    rel_path: rel_path.clone(),
                };
                if !path.is_empty() {
                    sources_by_path.insert(path, snapshot.clone());
                }
                if !rel_path.is_empty() {
                    sources_by_path.insert(rel_path, snapshot);
                }
            }
        }

        let mut changed: Vec<String> = Vec::new();
        let mut deleted_stale: Vec<String> = Vec::new();
        let mut deleted_keep_status: Vec<String> = Vec::new();
        let mut restored: Vec<String> = Vec::new();
        let mut reflections: Vec<StructuralTaskEnvelope> = Vec::new();

        for candidate in candidates.values() {
            let facts = structural_facts(
                candidate,
                &sources,
                &sources_by_path,
                &head_oid,
                project_name,
            );
            let domain = StructuralDomain::new(&facts);
            let reflection = StructuralReflection {
                memory_id: candidate.memory_id.clone(),
                kind: candidate.kind.clone(),
                visibility: candidate.visibility.clone(),
                owner: candidate.owner.clone(),
                source_path: candidate_source_path(candidate, &sources),
                momentum_acc: candidate.momentum_acc,
                deleted: false,
            };
            let mut recorder = StructuralRecorder::new(project_name, &facts, reflection);
            let outcome = decide(&domain, DecisionPolicy::deterministic(), &mut recorder).map_err(
                |error| {
                    SearchError::other(format!(
                        "structural decision for {}: {error}",
                        candidate.memory_id
                    ))
                },
            )?;
            let conclusion = match outcome {
                DecisionOutcome::Verdict(verdict) => verdict.conclusion,
                DecisionOutcome::Task(task) => {
                    // The only tense case is a new signature change. The
                    // caller applies its deterministic action and flushes the
                    // recorder's envelope; anything else is a domain bug.
                    if task.brief.fact("signature_changed") != Some("true") {
                        return Err(SearchError::other(format!(
                            "structural invalidation abstained for {}: {}",
                            candidate.memory_id, task.reason
                        )));
                    }
                    StructuralConclusion {
                        verdict: StructuralVerdict::ChangedSignature,
                        action: StructuralAction::MarkChanged { reflection: true },
                    }
                }
            };
            match conclusion.action {
                StructuralAction::NoOp => {}
                StructuralAction::MarkChanged { reflection } => {
                    changed.push(candidate.memory_id.clone());
                    if reflection {
                        if let Some(envelope) = recorder.take_task() {
                            reflections.push(envelope);
                        }
                    }
                }
                StructuralAction::MarkDeleted { stale } => {
                    if stale {
                        deleted_stale.push(candidate.memory_id.clone());
                    } else {
                        deleted_keep_status.push(candidate.memory_id.clone());
                    }
                    if let Some(envelope) = recorder.take_task() {
                        reflections.push(envelope);
                    }
                }
                StructuralAction::Restore => restored.push(candidate.memory_id.clone()),
            }
        }

        for batch in changed.chunks(STRUCTURAL_BATCH_SIZE) {
            let sql = structural_changed_statement(batch)?;
            db.execute(&sql).await.map_err(|e| {
                SearchError::other(format!("mark memory structurally changed: {e}"))
            })?;
        }
        for batch in deleted_stale.chunks(STRUCTURAL_BATCH_SIZE) {
            let sql = structural_deleted_statement(batch, &head_oid, true)?;
            db.execute(&sql).await.map_err(|e| {
                SearchError::other(format!("mark memory structurally deleted: {e}"))
            })?;
        }
        for batch in deleted_keep_status.chunks(STRUCTURAL_BATCH_SIZE) {
            let sql = structural_deleted_statement(batch, &head_oid, false)?;
            db.execute(&sql).await.map_err(|e| {
                SearchError::other(format!("mark pinned/slow memory structurally deleted: {e}"))
            })?;
        }
        for batch in restored.chunks(STRUCTURAL_BATCH_SIZE) {
            let sql = restore_structural_state_statement(batch)?;
            db.execute(&sql)
                .await
                .map_err(|e| SearchError::other(format!("restore memory structural state: {e}")))?;
        }

        let mut queued_clusters = HashSet::new();
        for envelope in &reflections {
            if !queued_clusters.insert(envelope.cluster_id.clone()) {
                continue;
            }
            if enqueue_structural_reflection(db.as_ref(), envelope).await {
                report.reflection_queued += 1;
            }
        }

        report.changed = changed.len();
        report.deleted = deleted_stale.len() + deleted_keep_status.len();
        report.restored = restored.len();
        report.elapsed_ms = started.elapsed().as_millis();
        log_structural_report(&report);
        Ok(report)
    }

    /// `PromoteDirtyAnchorsForRepo: completes the promote_on_commit
    /// contract (the world-state spec) — for memories flagged
    /// promote_on_commit with a worktree hash, once a commit containing the
    /// path with exactly those bytes lands (i.e. after ingest), bind I to
    /// that commit and clear the dirty flags. Returns the promoted count.
    pub async fn promote_dirty_anchors_for_repo(&self, repo_path: &str) -> Result<usize> {
        if self.db.is_none() {
            return Err(SearchError::DatabaseNotConnected);
        }
        if repo_path.is_empty() {
            return Ok(0);
        }
        let Some(anchors) = &self.git_anchors else {
            return Ok(0);
        };
        let db = self.require_db()?;
        let sql = "SELECT id, provenance.worktree_hash AS worktree_hash, provenance.source_path AS source_path FROM memory WHERE provenance.promote_on_commit = true AND introduced_in_oid = NONE;";
        let outcome = db
            .execute(sql)
            .await
            .map_err(|e| SearchError::other(format!("promote dirty anchors: {e}")))?;
        let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
        let mut promoted = 0;
        for row in rows::object_rows(&rows_values) {
            let mut id = rows::scalar_string(rows::field(row, "id"))
                .trim()
                .to_string();
            if id.is_empty() {
                id = rows::record_id(rows::field(row, "id"));
            }
            let path = rows::scalar_string(rows::field(row, "source_path"))
                .trim()
                .to_string();
            let want_hash = rows::scalar_string(rows::field(row, "worktree_hash"))
                .trim()
                .to_string();
            if id.is_empty() || path.is_empty() || want_hash.is_empty() {
                continue;
            }
            if super::validate_memory_id(&id).is_err() {
                continue;
            }
            let history = match anchors.file_history(repo_path, &path).await {
                Ok(h) => h,
                Err(_) => continue,
            };
            let history = &history[..history.len().min(PROMOTE_SCAN_LIMIT)];
            for oid in history {
                let content = match anchors.file_at_ref(repo_path, oid, &path).await {
                    Ok(Some(bytes)) => bytes,
                    _ => continue,
                };
                if super::gitbound::hash_bytes(&content) != want_hash {
                    continue;
                }
                let sql = format!(
                    "UPDATE {id} SET introduced_in_oid = '{oid}', provenance.introduced_in_commit = {}, provenance.dirty = false, provenance.promote_on_commit = false, updated_at = time::now();",
                    ibis_db::ids::format_record_id("commit", oid)
                );
                if let Err(e) = db.execute(&sql).await {
                    return Err(SearchError::other(format!("promote dirty anchors: {e}")));
                }
                promoted += 1;
                break;
            }
        }
        Ok(promoted)
    }
}

/// Raw record key used to join an edge `out` value with the source snapshot
/// row. `source_file` ids use array keys, so `RecordId` values are compared by
/// their canonical SQL rendering instead of a flattened string.
fn record_key(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_string(),
        Value::RecordId(_) => value.to_sql(),
        Value::None | Value::Null => String::new(),
        other => rows::record_id(other).trim().to_string(),
    }
}

fn is_changed_state(state: &str) -> bool {
    state.trim().eq_ignore_ascii_case("changed")
}

fn is_deleted_state(state: &str) -> bool {
    state.trim().eq_ignore_ascii_case("deleted")
}

fn is_invalid_state(state: &str) -> bool {
    is_changed_state(state) || is_deleted_state(state)
}

/// Signature > body > valid. A deleted source wins over a changed one (the
/// stronger invalidation), and an all-unknown set is a no-op. Returns the
/// aggregate verdict plus the snapshot that produced it, so the decision
/// brief's raw source facts can never disagree with the verdict.
fn classify_candidate<'a>(
    candidate: &StructuralCandidate,
    sources: &'a BTreeMap<String, StructuralSource>,
    sources_by_path: &'a BTreeMap<String, StructuralSource>,
) -> (StructuralVerdict, Option<&'a StructuralSource>) {
    if candidate.sources.is_empty() {
        let path = candidate.stored_source_path.trim();
        if path.is_empty() {
            return (StructuralVerdict::Unknown, None);
        }
        let snapshot = sources_by_path.get(path);
        return (classify_snapshot(candidate, snapshot), snapshot);
    }

    let stored_path = candidate.stored_source_path.trim();
    let mut any_missing = false;
    let mut all_present: Vec<&'a StructuralSource> = Vec::new();
    let mut matching: Vec<&'a StructuralSource> = Vec::new();
    for source in &candidate.sources {
        match sources.get(&record_key(source)) {
            None => any_missing = true,
            Some(snapshot) => {
                all_present.push(snapshot);
                if !stored_path.is_empty()
                    && (snapshot.path == stored_path || snapshot.rel_path == stored_path)
                {
                    matching.push(snapshot);
                }
            }
        }
    }

    // The stored anchor belongs to one source file. Prefer the edge whose
    // path matches provenance.source_path (a memory may derive from several
    // files; comparing the anchor against all of them would be a guaranteed
    // false positive).
    let selected: &[&'a StructuralSource] = if !matching.is_empty() {
        &matching
    } else {
        &all_present
    };

    let mut any_valid = false;
    let mut any_deleted = any_missing && selected.is_empty();
    let mut any_signature = false;
    let mut any_body = false;
    for snapshot in selected {
        match classify_snapshot(candidate, Some(snapshot)) {
            StructuralVerdict::Deleted => any_deleted = true,
            StructuralVerdict::ChangedSignature => any_signature = true,
            StructuralVerdict::ChangedBody => any_body = true,
            StructuralVerdict::Valid => any_valid = true,
            StructuralVerdict::Unknown => {}
        }
    }
    let verdict = if any_deleted {
        StructuralVerdict::Deleted
    } else if any_signature {
        StructuralVerdict::ChangedSignature
    } else if any_body {
        StructuralVerdict::ChangedBody
    } else if any_valid {
        StructuralVerdict::Valid
    } else {
        StructuralVerdict::Unknown
    };
    let representative = selected
        .iter()
        .copied()
        .find(|snapshot| classify_snapshot(candidate, Some(snapshot)) == verdict)
        .or_else(|| selected.first().copied());
    (verdict, representative)
}

/// Classifies one memory against one source snapshot (`None` = deleted).
fn classify_snapshot(
    candidate: &StructuralCandidate,
    snapshot: Option<&StructuralSource>,
) -> StructuralVerdict {
    let Some(snapshot) = snapshot else {
        return StructuralVerdict::Deleted;
    };
    if snapshot.anchor.is_empty() {
        return StructuralVerdict::Unknown;
    }
    if snapshot.anchor != candidate.stored_anchor {
        return StructuralVerdict::ChangedSignature;
    }
    if !candidate.stored_source_hash.is_empty()
        && !snapshot.hash.is_empty()
        && snapshot.hash != candidate.stored_source_hash
    {
        return StructuralVerdict::ChangedBody;
    }
    StructuralVerdict::Valid
}

/// Prefers the durable provenance path, then the current source snapshot path
/// (the latter is all a deleted source may leave behind).
fn candidate_source_path(
    candidate: &StructuralCandidate,
    sources: &BTreeMap<String, StructuralSource>,
) -> String {
    if !candidate.stored_source_path.is_empty() {
        return candidate.stored_source_path.clone();
    }
    for source in &candidate.sources {
        if let Some(snapshot) = sources.get(&record_key(source)) {
            if !snapshot.path.is_empty() {
                return snapshot.path.clone();
            }
            if !snapshot.rel_path.is_empty() {
                return snapshot.rel_path.clone();
            }
        }
    }
    String::new()
}

/// Renders validated memory ids for an inline `id IN [...]` list. Only
/// `memory` record ids reach this point (`validate_memory_id`), so the
/// identifiers are safe to interpolate.
fn inline_memory_ids(ids: &[String]) -> Result<String> {
    let mut rendered = Vec::with_capacity(ids.len());
    for id in ids {
        super::validate_memory_id(id)?;
        rendered.push(ibis_db::ids::format_record_id(super::TABLE_MEMORY, id));
    }
    Ok(rendered.join(", "))
}

/// Batched `structural_state='changed'` write (status stays `current`; the
/// decay multiplier owns the ranking penalty).
pub(crate) fn structural_changed_statement(ids: &[String]) -> Result<String> {
    let list = inline_memory_ids(ids)?;
    Ok(format!(
        "UPDATE {} SET structural_state = 'changed', updated_at = time::now() WHERE id IN [{list}] AND status = 'current';",
        super::TABLE_MEMORY
    ))
}

/// Batched `structural_state='deleted'` write. `mark_stale` is false for
/// pinned/slow rows: they carry the state but keep their status (spec §4.2).
pub(crate) fn structural_deleted_statement(
    ids: &[String],
    head_oid: &str,
    mark_stale: bool,
) -> Result<String> {
    let list = inline_memory_ids(ids)?;
    let head = if mark_stale && !head_oid.is_empty() {
        format!(
            ", invalidated_at_oid = '{head_oid}', provenance.invalidated_at_commit = {}",
            ibis_db::ids::format_record_id("commit", head_oid)
        )
    } else {
        String::new()
    };
    let status = if mark_stale { ", status = 'stale'" } else { "" };
    Ok(format!(
        "UPDATE {} SET structural_state = 'deleted'{status}{head}, updated_at = time::now() WHERE id IN [{list}] AND status = 'current';",
        super::TABLE_MEMORY
    ))
}

/// Restores `structural_state='valid'` when the source matches again. The
/// status is deliberately untouched (rescue-on-access owns `stale -> current`).
pub(crate) fn restore_structural_state_statement(ids: &[String]) -> Result<String> {
    let list = inline_memory_ids(ids)?;
    Ok(format!(
        "UPDATE {} SET structural_state = 'valid', updated_at = time::now() WHERE id IN [{list}] AND structural_state IN ['changed', 'deleted'];",
        super::TABLE_MEMORY
    ))
}

/// Resolves the T2.4 cluster key from the memory's project/scope/kind/path.
/// The T2.5 executor skips a missing cluster; the task still records the
/// invalidation for the reflection queue.
fn reflection_cluster_id(project_name: &str, reflection: &StructuralReflection) -> Option<String> {
    let hints = ClusterHints {
        project: project_name.to_string(),
        visibility: reflection.visibility.clone(),
        owner: reflection.owner.clone(),
        kind: reflection.kind.clone(),
        path: (!reflection.source_path.is_empty()).then(|| reflection.source_path.clone()),
        ..Default::default()
    };
    resolve_cluster_key(ClusterEvent::Memory, &hints).map(|key| key.record_id())
}

/// Queues one `memory_reflect` task through the durable task table (the same
/// envelope T2.4 uses). The envelope is built by the domain recorder; this
/// function only executes it. The UNIQUE `active_key` is the idempotency
/// barrier: a duplicate is logged and ignored, never an error for the pass.
async fn enqueue_structural_reflection(
    db: &dyn ibis_db::Executor,
    envelope: &StructuralTaskEnvelope,
) -> bool {
    let key = uuid::Uuid::new_v4().simple().to_string();
    let task_id = ibis_db::ids::format_record_id("task", &key);

    let mut params = Object::new();
    params.insert("max_items".to_string(), Value::from_t(1i64));
    params.insert("max_llm_summaries".to_string(), Value::from_t(0i64));
    params.insert("mode".to_string(), Value::from_t("memory_reflect"));
    params.insert(
        "cluster_id".to_string(),
        Value::from_t(envelope.cluster_id.as_str()),
    );
    params.insert(
        "invariant_id".to_string(),
        Value::from_t(envelope.invariant_id.as_str()),
    );
    params.insert(
        "momentum_acc".to_string(),
        Value::from_t(envelope.momentum_acc),
    );

    let sql = format!(
        "CREATE {task_id} SET kind = 'memory_reflect', status = 'queued', project = $project, \
         params = $params, active_key = $active_key, requested_by = 'structural_invalidation';"
    );
    let mut vars = ibis_db::executor::Vars::new();
    vars.insert("project".into(), Value::from_t(envelope.project.as_str()));
    vars.insert("params".into(), Value::Object(params));
    vars.insert(
        "active_key".into(),
        Value::from_t(envelope.active_key.as_str()),
    );
    match db.smart_query(&sql, vars).await {
        Ok(_) => true,
        Err(err) => {
            tracing::debug!(
                target: "structural_invalidation",
                cluster = %envelope.cluster_id,
                "structural_reflection_already_queued_or_failed: {err}"
            );
            false
        }
    }
}

/// One bounded metric line per pass (counts + elapsed, no ids/paths).
fn log_structural_report(report: &StructuralInvalidationReport) {
    tracing::info!(
        target: "structural_invalidation",
        scanned = report.scanned,
        changed = report.changed,
        deleted = report.deleted,
        restored = report.restored,
        reflection_queued = report.reflection_queued,
        elapsed_ms = report.elapsed_ms,
        "structural_invalidation"
    );
}

/// `staleMarkStatement: marks a memory stale, binding X(m) := HEAD when
/// the git axis is available (the world-state spec). The HEAD oid is a
/// git-verified full hash, so the record literal stays inline.
pub(crate) fn stale_mark_statement(memory_id: &str, head_oid: &str) -> String {
    if head_oid.is_empty() {
        return format!(
            "UPDATE {memory_id} SET status = 'stale', updated_at = time::now() WHERE status = 'current';"
        );
    }
    format!(
        "UPDATE {memory_id} SET status = 'stale', invalidated_at_oid = '{head_oid}', provenance.invalidated_at_commit = {}, updated_at = time::now() WHERE status = 'current';",
        ibis_db::ids::format_record_id("commit", head_oid)
    )
}

/// WQ-13 C1: the structural invalidation decision domain.
///
/// The pass keeps the batch reads and the SQL writers; the domain turns one
/// candidate into raw facts, enforces the pinned/slow and idempotence laws,
/// and records a rationale + undo. The tense case (a new signature change) and
/// every deletion buffer the existing `memory_reflect` envelope; the pass
/// flushes it. The domain never writes the store and never touches the decay
/// or access columns.
mod structural_domain {
    use std::collections::BTreeMap;

    use ibis_decide::{
        Brief, Confidence, DecisionDomain, Evidence, HardHit, Invariant, Judgement, Recorder,
        ReversibleBy, Task, Tension, Verdict,
    };

    use super::{
        classify_candidate, is_changed_state, is_deleted_state, is_invalid_state,
        reflection_cluster_id, StructuralCandidate, StructuralReflection, StructuralSource,
        StructuralVerdict,
    };

    /// The write the pass must apply for one candidate.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum StructuralAction {
        NoOp,
        MarkChanged { reflection: bool },
        MarkDeleted { stale: bool },
        Restore,
    }

    /// The domain conclusion: the existing verdict plus the action to apply.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct StructuralConclusion {
        pub(super) verdict: StructuralVerdict,
        pub(super) action: StructuralAction,
    }

    /// Raw facts for one candidate. No scores and no decay/access columns.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct StructuralFacts {
        memory_id: String,
        kind: String,
        visibility: String,
        owner: String,
        tier: String,
        pinned: bool,
        stored_anchor: String,
        stored_source_hash: String,
        stored_source_path: String,
        source_present: bool,
        source_anchor: String,
        source_hash: String,
        source_path: String,
        signature_changed: bool,
        body_changed: bool,
        deleted: bool,
        structural_state: String,
        head_oid: String,
        project_name: String,
    }

    impl StructuralFacts {
        /// The brief's evidence, in a fixed order. Only facts: no score.
        fn evidence(&self, observed_at: u64) -> Vec<Evidence> {
            vec![
                Evidence::fact("memory_id", "memory", observed_at, self.memory_id.as_str()),
                Evidence::fact("kind", "memory", observed_at, self.kind.as_str()),
                Evidence::fact(
                    "visibility",
                    "memory",
                    observed_at,
                    self.visibility.as_str(),
                ),
                Evidence::fact("owner", "memory", observed_at, self.owner.as_str()),
                Evidence::fact("tier", "memory", observed_at, self.tier.as_str()),
                Evidence::fact("pinned", "memory", observed_at, bool_fact(self.pinned)),
                Evidence::fact(
                    "stored_anchor",
                    "memory",
                    observed_at,
                    self.stored_anchor.as_str(),
                ),
                Evidence::fact(
                    "stored_source_hash",
                    "memory",
                    observed_at,
                    self.stored_source_hash.as_str(),
                ),
                Evidence::fact(
                    "stored_source_path",
                    "memory",
                    observed_at,
                    self.stored_source_path.as_str(),
                ),
                Evidence::fact(
                    "source_present",
                    "source_file",
                    observed_at,
                    bool_fact(self.source_present),
                ),
                Evidence::fact(
                    "source_anchor",
                    "source_file",
                    observed_at,
                    self.source_anchor.as_str(),
                ),
                Evidence::fact(
                    "source_hash",
                    "source_file",
                    observed_at,
                    self.source_hash.as_str(),
                ),
                Evidence::fact(
                    "source_path",
                    "source_file",
                    observed_at,
                    self.source_path.as_str(),
                ),
                Evidence::fact(
                    "signature_changed",
                    "structural",
                    observed_at,
                    bool_fact(self.signature_changed),
                ),
                Evidence::fact(
                    "body_changed",
                    "structural",
                    observed_at,
                    bool_fact(self.body_changed),
                ),
                Evidence::fact(
                    "deleted",
                    "structural",
                    observed_at,
                    bool_fact(self.deleted),
                ),
                Evidence::fact(
                    "structural_state",
                    "memory",
                    observed_at,
                    self.structural_state.as_str(),
                ),
                Evidence::fact("head_oid", "git", observed_at, self.head_oid.as_str()),
                Evidence::fact(
                    "project_name",
                    "caller",
                    observed_at,
                    self.project_name.as_str(),
                ),
            ]
        }
    }

    /// Builds the facts for one candidate from the batch reads.
    pub(super) fn structural_facts(
        candidate: &StructuralCandidate,
        sources: &BTreeMap<String, StructuralSource>,
        sources_by_path: &BTreeMap<String, StructuralSource>,
        head_oid: &str,
        project_name: &str,
    ) -> StructuralFacts {
        let (verdict, snapshot) = classify_candidate(candidate, sources, sources_by_path);
        StructuralFacts {
            memory_id: candidate.memory_id.clone(),
            kind: candidate.kind.clone(),
            visibility: candidate.visibility.clone(),
            owner: candidate.owner.clone(),
            tier: candidate.tier.clone(),
            pinned: candidate.pinned,
            stored_anchor: candidate.stored_anchor.clone(),
            stored_source_hash: candidate.stored_source_hash.clone(),
            stored_source_path: candidate.stored_source_path.clone(),
            source_present: snapshot.is_some(),
            source_anchor: snapshot
                .map(|source| source.anchor.clone())
                .unwrap_or_default(),
            source_hash: snapshot
                .map(|source| source.hash.clone())
                .unwrap_or_default(),
            source_path: snapshot
                .map(|source| {
                    if source.path.is_empty() {
                        source.rel_path.clone()
                    } else {
                        source.path.clone()
                    }
                })
                .unwrap_or_default(),
            signature_changed: verdict == StructuralVerdict::ChangedSignature,
            body_changed: verdict == StructuralVerdict::ChangedBody,
            deleted: verdict == StructuralVerdict::Deleted,
            structural_state: candidate.structural_state.clone(),
            head_oid: head_oid.to_string(),
            project_name: project_name.to_string(),
        }
    }

    /// One domain per candidate: facts in, conclusion out.
    pub(super) struct StructuralDomain<'a> {
        facts: &'a StructuralFacts,
        invariants: Vec<Invariant<StructuralConclusion>>,
    }

    impl<'a> StructuralDomain<'a> {
        pub(super) fn new(facts: &'a StructuralFacts) -> Self {
            Self {
                facts,
                invariants: vec![
                    Invariant::hard(
                        "missing_anchor_is_noop",
                        "a memory with no stored structural anchor has nothing to compare; \
                         the pass must not write it",
                        missing_anchor_is_noop,
                    ),
                    Invariant::hard(
                        "pinned_or_slow_never_stale",
                        "a pinned or slow memory never goes stale, even when its source is \
                         gone (WQ-9 §4.2)",
                        pinned_or_slow_never_stale,
                    ),
                    Invariant::hard(
                        "deleted_marks_stale",
                        "a deleted source marks a non-pinned, non-slow memory stale",
                        deleted_marks_stale,
                    ),
                    Invariant::hard(
                        "valid_restores",
                        "a source that matches again restores a previously changed/deleted \
                         memory",
                        valid_restores,
                    ),
                    Invariant::hard(
                        "body_change_marks_changed",
                        "a body-only change marks the memory changed without a reflection",
                        body_change_marks_changed,
                    ),
                ],
            }
        }
    }

    impl DecisionDomain for StructuralDomain<'_> {
        type Conclusion = StructuralConclusion;

        fn collect(&self) -> Brief {
            Brief::new(
                self.facts.memory_id.clone(),
                self.facts.evidence(observed_at()),
                tension(self.facts),
            )
        }

        fn invariants(&self) -> &[Invariant<Self::Conclusion>] {
            &self.invariants
        }

        fn judge(&self, brief: &Brief) -> Judgement<Self::Conclusion> {
            let verdict = verdict_from_facts(brief);
            let state = fact(brief, "structural_state");
            let previous = previous_state(state);
            let (action, rationale) = match verdict {
                StructuralVerdict::Deleted => {
                    if is_deleted_state(state) {
                        (
                            StructuralAction::NoOp,
                            format!(
                                "the source is still gone but the memory is already `deleted` \
                                 (previous state `{previous}`); a second run writes nothing"
                            ),
                        )
                    } else if fact_bool(brief, "pinned") || is_slow(brief) {
                        (
                            StructuralAction::MarkDeleted { stale: false },
                            format!(
                                "the source `{}` is gone; the memory is {} so `structural_state` \
                                 becomes `deleted` and the status is kept",
                                fact(brief, "stored_source_path"),
                                pinned_slow_label(brief),
                            ),
                        )
                    } else {
                        (
                            StructuralAction::MarkDeleted { stale: true },
                            format!(
                                "the source `{}` is gone; the memory is neither pinned nor slow, \
                                 so `structural_state` becomes `deleted` and `status` becomes \
                                 `stale`",
                                fact(brief, "stored_source_path"),
                            ),
                        )
                    }
                }
                StructuralVerdict::ChangedSignature => {
                    if is_changed_state(state) {
                        (
                            StructuralAction::NoOp,
                            format!(
                                "the source anchor still differs (`{}` -> `{}`) but the memory is \
                                 already `changed` (previous state `{previous}`); a second run \
                                 writes nothing",
                                fact(brief, "stored_anchor"),
                                fact(brief, "source_anchor"),
                            ),
                        )
                    } else {
                        (
                            StructuralAction::MarkChanged { reflection: true },
                            format!(
                                "the source anchor for `{}` moved from `{}` to `{}`; the \
                                 signature is the stronger signal, so the memory is marked \
                                 `changed` and one reflection is queued",
                                fact(brief, "stored_source_path"),
                                fact(brief, "stored_anchor"),
                                fact(brief, "source_anchor"),
                            ),
                        )
                    }
                }
                StructuralVerdict::ChangedBody => {
                    if is_changed_state(state) {
                        (
                            StructuralAction::NoOp,
                            format!(
                                "the source body still differs (`{}` -> `{}`) but the memory is \
                                 already `changed` (previous state `{previous}`); a second run \
                                 writes nothing",
                                fact(brief, "stored_source_hash"),
                                fact(brief, "source_hash"),
                            ),
                        )
                    } else {
                        (
                            StructuralAction::MarkChanged { reflection: false },
                            format!(
                                "the source anchor `{}` matches for `{}` but the body hash moved \
                                 from `{}` to `{}`; a body change is marked `changed` without a \
                                 reflection",
                                fact(brief, "stored_anchor"),
                                fact(brief, "stored_source_path"),
                                fact(brief, "stored_source_hash"),
                                fact(brief, "source_hash"),
                            ),
                        )
                    }
                }
                StructuralVerdict::Valid => {
                    if is_invalid_state(state) {
                        (
                            StructuralAction::Restore,
                            format!(
                                "the source anchor `{}` and hash `{}` match `{}` again; the memory \
                                 is restored from `{previous}` to `valid`",
                                fact(brief, "source_anchor"),
                                fact(brief, "source_hash"),
                                fact(brief, "stored_source_path"),
                            ),
                        )
                    } else {
                        (
                            StructuralAction::NoOp,
                            format!(
                                "the source anchor `{}` and hash `{}` match `{}` and the memory is \
                                 already `{previous}`; nothing to restore",
                                fact(brief, "source_anchor"),
                                fact(brief, "source_hash"),
                                fact(brief, "stored_source_path"),
                            ),
                        )
                    }
                }
                StructuralVerdict::Unknown => (
                    StructuralAction::NoOp,
                    format!(
                        "the memory has no usable source snapshot (source present: {}, source \
                         anchor: `{}`); nothing is compared",
                        fact(brief, "source_present"),
                        fact(brief, "source_anchor"),
                    ),
                ),
            };
            Judgement {
                conclusion: StructuralConclusion { verdict, action },
                confidence: Confidence::Certain,
                rationale,
                reversible_by: undo(action, state),
            }
        }
    }

    /// One recorder per candidate: logs the decision and buffers the existing
    /// `memory_reflect` envelope when the decision needs a reflection.
    pub(super) struct StructuralRecorder<'a> {
        facts: &'a StructuralFacts,
        project_name: String,
        reflection: StructuralReflection,
        buffered: Option<StructuralTaskEnvelope>,
        observed_at: u64,
    }

    impl<'a> StructuralRecorder<'a> {
        pub(super) fn new(
            project_name: &str,
            facts: &'a StructuralFacts,
            reflection: StructuralReflection,
        ) -> Self {
            Self {
                facts,
                project_name: project_name.to_string(),
                reflection,
                buffered: None,
                observed_at: observed_at(),
            }
        }

        /// The envelope the pass must flush, if the decision needs a reflection.
        pub(super) fn take_task(&mut self) -> Option<StructuralTaskEnvelope> {
            self.buffered.take()
        }

        fn buffer(&mut self, deleted: bool) {
            if self.buffered.is_some() {
                return;
            }
            let mut reflection = self.reflection.clone();
            reflection.deleted = deleted;
            let Some(cluster_id) = reflection_cluster_id(&self.project_name, &reflection) else {
                tracing::debug!(
                    target: "structural_invalidation",
                    memory = %reflection.memory_id,
                    "structural_reflection_has_no_cluster"
                );
                return;
            };
            self.buffered = Some(StructuralTaskEnvelope::new(
                &self.project_name,
                cluster_id,
                &reflection,
            ));
        }
    }

    impl Recorder<StructuralConclusion> for StructuralRecorder<'_> {
        fn record_verdict(&mut self, verdict: &Verdict<StructuralConclusion>) {
            let deleted = matches!(
                verdict.conclusion.action,
                StructuralAction::MarkDeleted { .. }
            );
            let needs_reflection = matches!(
                verdict.conclusion.action,
                StructuralAction::MarkChanged { reflection: true }
                    | StructuralAction::MarkDeleted { .. }
            );
            if needs_reflection {
                self.buffer(deleted);
            }
            let evidence = self.facts.evidence(self.observed_at);
            tracing::debug!(
                target: "structural_invalidation",
                subject = %verdict.subject,
                outcome = "verdict",
                verdict = verdict_name(verdict.conclusion.verdict),
                action = action_name(verdict.conclusion.action),
                confidence = confidence_name(verdict.confidence),
                rationale = %verdict.rationale,
                evidence = ?evidence,
                invariants = ?verdict.invariants_applied,
                reversible_by = ?verdict.reversible_by,
                reflection_queued = needs_reflection,
                "memory.structural.decision"
            );
        }

        fn record_task(&mut self, task: &Task) {
            self.buffer(false);
            let reversible_by = undo(
                StructuralAction::MarkChanged { reflection: true },
                &self.facts.structural_state,
            );
            tracing::debug!(
                target: "structural_invalidation",
                subject = %task.subject,
                outcome = "task",
                verdict = "changed_signature",
                action = "mark_changed(reflection=true)",
                policy = task.policy.as_str(),
                reason = %task.reason,
                evidence = ?task.brief.evidence,
                invariants = ?task.invariants_applied,
                reversible_by = ?reversible_by,
                reflection_queued = self.buffered.is_some(),
                "memory.structural.decision"
            );
        }
    }

    /// The existing structural `memory_reflect` envelope, built by the
    /// recorder and executed by the pass.
    #[derive(Debug, Clone, PartialEq)]
    pub(super) struct StructuralTaskEnvelope {
        pub(super) project: String,
        pub(super) cluster_id: String,
        pub(super) invariant_id: String,
        pub(super) momentum_acc: f64,
        pub(super) active_key: String,
    }

    impl StructuralTaskEnvelope {
        fn new(project_name: &str, cluster_id: String, reflection: &StructuralReflection) -> Self {
            let momentum_acc = if reflection.deleted {
                reflection.momentum_acc.max(1.0)
            } else {
                reflection.momentum_acc.max(0.9)
            };
            Self {
                project: project_name.trim().to_string(),
                active_key: format!("memory_reflect:{}", cluster_id.trim().to_lowercase()),
                invariant_id: ibis_db::ids::format_record_id(
                    crate::memory::TABLE_MEMORY,
                    &reflection.memory_id,
                ),
                cluster_id,
                momentum_acc,
            }
        }
    }

    /// The only tense case is a *new* signature change; an already-recorded
    /// change is quiet so the second run stays idempotent.
    fn tension(facts: &StructuralFacts) -> Tension {
        if facts.signature_changed && !is_changed_state(&facts.structural_state) {
            Tension::Tense {
                reason: format!(
                    "the source signature for `{}` moved (`{}` -> `{}`) and the memory is not \
                     yet marked changed",
                    facts.stored_source_path, facts.stored_anchor, facts.source_anchor,
                ),
            }
        } else {
            Tension::Quiet
        }
    }

    fn missing_anchor_is_noop(brief: &Brief) -> Option<HardHit<StructuralConclusion>> {
        if !fact(brief, "stored_anchor").trim().is_empty() {
            return None;
        }
        Some(HardHit {
            detail: "the memory has no stored anchor to compare".to_string(),
            conclusion: StructuralConclusion {
                verdict: StructuralVerdict::Unknown,
                action: StructuralAction::NoOp,
            },
            reversible_by: ReversibleBy::None,
        })
    }

    fn pinned_or_slow_never_stale(brief: &Brief) -> Option<HardHit<StructuralConclusion>> {
        if !fact_bool(brief, "deleted") || is_deleted_state(fact(brief, "structural_state")) {
            return None;
        }
        let pinned = fact_bool(brief, "pinned");
        let slow = is_slow(brief);
        if !pinned && !slow {
            return None;
        }
        Some(HardHit {
            detail: format!(
                "the source `{}` is gone and the memory is {}; the state becomes `deleted` but \
                 the status is kept",
                fact(brief, "stored_source_path"),
                pinned_slow_label(brief),
            ),
            conclusion: StructuralConclusion {
                verdict: StructuralVerdict::Deleted,
                action: StructuralAction::MarkDeleted { stale: false },
            },
            reversible_by: undo(
                StructuralAction::MarkDeleted { stale: false },
                fact(brief, "structural_state"),
            ),
        })
    }

    fn deleted_marks_stale(brief: &Brief) -> Option<HardHit<StructuralConclusion>> {
        if !fact_bool(brief, "deleted")
            || is_deleted_state(fact(brief, "structural_state"))
            || fact_bool(brief, "pinned")
            || is_slow(brief)
        {
            return None;
        }
        Some(HardHit {
            detail: format!(
                "the source `{}` is gone and the memory is neither pinned nor slow; the state \
                 becomes `deleted` and the status `stale`",
                fact(brief, "stored_source_path"),
            ),
            conclusion: StructuralConclusion {
                verdict: StructuralVerdict::Deleted,
                action: StructuralAction::MarkDeleted { stale: true },
            },
            reversible_by: undo(
                StructuralAction::MarkDeleted { stale: true },
                fact(brief, "structural_state"),
            ),
        })
    }

    fn valid_restores(brief: &Brief) -> Option<HardHit<StructuralConclusion>> {
        if verdict_from_facts(brief) != StructuralVerdict::Valid {
            return None;
        }
        let state = fact(brief, "structural_state");
        let action = if is_invalid_state(state) {
            StructuralAction::Restore
        } else {
            StructuralAction::NoOp
        };
        let detail = if is_invalid_state(state) {
            format!(
                "the source anchor `{}` and hash `{}` match `{}` again; the memory is restored \
                 from `{}` to `valid`",
                fact(brief, "source_anchor"),
                fact(brief, "source_hash"),
                fact(brief, "stored_source_path"),
                previous_state(state),
            )
        } else {
            format!(
                "the source matches `{}` and the memory is already `{}`; nothing to restore",
                fact(brief, "stored_source_path"),
                previous_state(state),
            )
        };
        Some(HardHit {
            detail,
            conclusion: StructuralConclusion {
                verdict: StructuralVerdict::Valid,
                action,
            },
            reversible_by: undo(action, state),
        })
    }

    fn body_change_marks_changed(brief: &Brief) -> Option<HardHit<StructuralConclusion>> {
        if !fact_bool(brief, "body_changed") || is_changed_state(fact(brief, "structural_state")) {
            return None;
        }
        Some(HardHit {
            detail: format!(
                "the source anchor `{}` matches for `{}` but the body hash moved from `{}` to \
                 `{}`; the state becomes `changed` with no reflection",
                fact(brief, "stored_anchor"),
                fact(brief, "stored_source_path"),
                fact(brief, "stored_source_hash"),
                fact(brief, "source_hash"),
            ),
            conclusion: StructuralConclusion {
                verdict: StructuralVerdict::ChangedBody,
                action: StructuralAction::MarkChanged { reflection: false },
            },
            reversible_by: undo(
                StructuralAction::MarkChanged { reflection: false },
                fact(brief, "structural_state"),
            ),
        })
    }

    fn verdict_from_facts(brief: &Brief) -> StructuralVerdict {
        if fact_bool(brief, "deleted") {
            StructuralVerdict::Deleted
        } else if fact_bool(brief, "signature_changed") {
            StructuralVerdict::ChangedSignature
        } else if fact_bool(brief, "body_changed") {
            StructuralVerdict::ChangedBody
        } else if fact_bool(brief, "source_present")
            && !fact(brief, "source_anchor").trim().is_empty()
        {
            StructuralVerdict::Valid
        } else {
            StructuralVerdict::Unknown
        }
    }

    fn undo(action: StructuralAction, state: &str) -> ReversibleBy {
        let previous = previous_state(state);
        match action {
            StructuralAction::NoOp => ReversibleBy::None,
            StructuralAction::MarkChanged { .. } => ReversibleBy::action(format!(
                "set `structural_state` back to `{previous}` and leave the status unchanged"
            )),
            StructuralAction::MarkDeleted { stale: true } => ReversibleBy::action(format!(
                "set `structural_state` back to `{previous}`, restore `status` to `current`, and \
                 clear `invalidated_at_oid`/`invalidated_at_commit`"
            )),
            StructuralAction::MarkDeleted { stale: false } => ReversibleBy::action(format!(
                "set `structural_state` back to `{previous}` (the status was not changed)"
            )),
            StructuralAction::Restore => {
                ReversibleBy::action(format!("set `structural_state` back to `{previous}`"))
            }
        }
    }

    fn fact<'a>(brief: &'a Brief, kind: &str) -> &'a str {
        brief.fact(kind).unwrap_or_default()
    }

    fn fact_bool(brief: &Brief, kind: &str) -> bool {
        fact(brief, kind).eq_ignore_ascii_case("true")
    }

    fn is_slow(brief: &Brief) -> bool {
        fact(brief, "tier").trim().eq_ignore_ascii_case("slow")
    }

    fn previous_state(state: &str) -> &str {
        let state = state.trim();
        if state.is_empty() {
            "none"
        } else {
            state
        }
    }

    fn pinned_slow_label(brief: &Brief) -> &'static str {
        match (fact_bool(brief, "pinned"), is_slow(brief)) {
            (true, true) => "pinned and slow",
            (true, false) => "pinned",
            (false, true) => "slow-tier",
            (false, false) => "neither pinned nor slow",
        }
    }

    fn bool_fact(value: bool) -> &'static str {
        if value {
            "true"
        } else {
            "false"
        }
    }

    fn verdict_name(verdict: StructuralVerdict) -> &'static str {
        match verdict {
            StructuralVerdict::Valid => "valid",
            StructuralVerdict::ChangedSignature => "changed_signature",
            StructuralVerdict::ChangedBody => "changed_body",
            StructuralVerdict::Deleted => "deleted",
            StructuralVerdict::Unknown => "unknown",
        }
    }

    fn action_name(action: StructuralAction) -> &'static str {
        match action {
            StructuralAction::NoOp => "noop",
            StructuralAction::MarkChanged { reflection: true } => "mark_changed(reflection=true)",
            StructuralAction::MarkChanged { reflection: false } => "mark_changed(reflection=false)",
            StructuralAction::MarkDeleted { stale: true } => "mark_deleted(stale=true)",
            StructuralAction::MarkDeleted { stale: false } => "mark_deleted(stale=false)",
            StructuralAction::Restore => "restore",
        }
    }

    fn confidence_name(confidence: Confidence) -> &'static str {
        match confidence {
            Confidence::Certain => "certain",
            Confidence::Probable => "probable",
            Confidence::Uncertain => "uncertain",
        }
    }

    fn observed_at() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default()
    }

    #[cfg(test)]
    mod tests {
        use ibis_decide::{decide, DecisionOutcome, DecisionPolicy, MemoryRecorder};

        use super::*;

        fn facts(
            signature_changed: bool,
            body_changed: bool,
            deleted: bool,
            state: &str,
        ) -> StructuralFacts {
            StructuralFacts {
                memory_id: "memory:⟨m1⟩".to_string(),
                kind: "fact".to_string(),
                visibility: "team".to_string(),
                owner: "tester".to_string(),
                tier: "medium".to_string(),
                pinned: false,
                stored_anchor: "anchor-old".to_string(),
                stored_source_hash: "hash-old".to_string(),
                stored_source_path: "src/f1.rs".to_string(),
                source_present: !deleted,
                source_anchor: if deleted {
                    String::new()
                } else if signature_changed {
                    "anchor-new".to_string()
                } else {
                    "anchor-old".to_string()
                },
                source_hash: if deleted {
                    String::new()
                } else if body_changed {
                    "hash-new".to_string()
                } else {
                    "hash-old".to_string()
                },
                source_path: if deleted {
                    String::new()
                } else {
                    "src/f1.rs".to_string()
                },
                signature_changed,
                body_changed,
                deleted,
                structural_state: state.to_string(),
                head_oid: "abc123".to_string(),
                project_name: "proj".to_string(),
            }
        }

        fn reflection() -> StructuralReflection {
            StructuralReflection {
                memory_id: "memory:⟨m1⟩".to_string(),
                kind: "fact".to_string(),
                visibility: "team".to_string(),
                owner: "tester".to_string(),
                source_path: "src/f1.rs".to_string(),
                momentum_acc: 0.0,
                deleted: false,
            }
        }

        fn decide_with(
            facts: &StructuralFacts,
        ) -> (
            DecisionOutcome<StructuralConclusion>,
            MemoryRecorder<StructuralConclusion>,
        ) {
            let domain = StructuralDomain::new(facts);
            let mut recorder = MemoryRecorder::new();
            let outcome =
                decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");
            (outcome, recorder)
        }

        #[test]
        fn signature_change_is_tense_and_the_judgement_explains_itself() {
            let facts = facts(true, false, false, "valid");
            let domain = StructuralDomain::new(&facts);
            let brief = domain.collect();
            assert!(brief.tension.is_tense());
            assert!(brief.tension_reason().unwrap().contains("signature"));

            let judgement = domain.judge(&brief);
            assert_eq!(
                judgement.conclusion.action,
                StructuralAction::MarkChanged { reflection: true }
            );
            assert!(judgement.rationale.contains("anchor-old"));
            assert!(judgement.rationale.contains("anchor-new"));
            match judgement.reversible_by {
                ReversibleBy::Action(action) => {
                    assert!(action.contains("structural_state"));
                    assert!(action.contains("valid"));
                }
                ReversibleBy::None => panic!("a signature change must be reversible"),
            }
        }

        #[test]
        fn signature_change_tasks_and_the_recorder_buffers_the_existing_envelope() {
            let facts = facts(true, false, false, "valid");
            let domain = StructuralDomain::new(&facts);
            let mut recorder = StructuralRecorder::new("proj", &facts, reflection());
            let outcome =
                decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");
            match outcome {
                DecisionOutcome::Task(task) => {
                    assert!(task.reason.contains("signature"));
                    assert_eq!(task.brief.fact("signature_changed"), Some("true"));
                }
                DecisionOutcome::Verdict(_) => panic!("a new signature change must be tense"),
            }
            let envelope = recorder.take_task().expect("buffered envelope");
            assert!(!envelope.cluster_id.is_empty());
            assert_eq!(envelope.invariant_id, "memory:⟨m1⟩");
            assert!((envelope.momentum_acc - 0.9).abs() < f64::EPSILON);
            assert_eq!(
                envelope.active_key,
                format!("memory_reflect:{}", envelope.cluster_id.to_lowercase())
            );
            assert_eq!(envelope.project, "proj");
        }

        #[test]
        fn pinned_deletion_is_forced_by_the_law_and_keeps_the_status() {
            let mut facts = facts(false, false, true, "valid");
            facts.pinned = true;
            let (outcome, recorder) = decide_with(&facts);
            let verdict = outcome.verdict().expect("forced verdict");
            assert_eq!(
                verdict.conclusion.action,
                StructuralAction::MarkDeleted { stale: false }
            );
            assert!(verdict
                .invariants_applied
                .iter()
                .any(|invariant| invariant.id == "pinned_or_slow_never_stale" && invariant.forced));
            assert!(verdict.rationale.contains("pinned_or_slow_never_stale"));
            assert_eq!(recorder.verdicts().len(), 1);
        }

        #[test]
        fn non_pinned_deletion_is_forced_stale() {
            let facts = facts(false, false, true, "valid");
            let (outcome, _) = decide_with(&facts);
            let verdict = outcome.verdict().expect("forced verdict");
            assert_eq!(
                verdict.conclusion.action,
                StructuralAction::MarkDeleted { stale: true }
            );
            assert!(verdict
                .invariants_applied
                .iter()
                .any(|invariant| invariant.id == "deleted_marks_stale" && invariant.forced));
        }

        #[test]
        fn body_change_marks_changed_without_a_reflection() {
            let facts = facts(false, true, false, "valid");
            let (outcome, _) = decide_with(&facts);
            let verdict = outcome.verdict().expect("forced verdict");
            assert_eq!(
                verdict.conclusion.action,
                StructuralAction::MarkChanged { reflection: false }
            );
            assert!(verdict
                .invariants_applied
                .iter()
                .any(|invariant| invariant.id == "body_change_marks_changed" && invariant.forced));
        }

        #[test]
        fn valid_source_restores_only_from_an_invalid_state() {
            let restored = facts(false, false, false, "changed");
            let (outcome, _) = decide_with(&restored);
            let verdict = outcome.verdict().expect("forced verdict");
            assert_eq!(verdict.conclusion.action, StructuralAction::Restore);

            let quiet = facts(false, false, false, "valid");
            let (outcome, _) = decide_with(&quiet);
            let verdict = outcome.verdict().expect("forced verdict");
            assert_eq!(verdict.conclusion.action, StructuralAction::NoOp);
        }

        #[test]
        fn second_run_is_quiet_for_a_recorded_change_or_deletion() {
            let changed = facts(true, false, false, "changed");
            assert!(!StructuralDomain::new(&changed).collect().tension.is_tense());
            let (outcome, _) = decide_with(&changed);
            assert_eq!(
                outcome.verdict().expect("verdict").conclusion.action,
                StructuralAction::NoOp
            );

            let deleted = facts(false, false, true, "deleted");
            assert!(!StructuralDomain::new(&deleted).collect().tension.is_tense());
            let (outcome, _) = decide_with(&deleted);
            assert_eq!(
                outcome.verdict().expect("verdict").conclusion.action,
                StructuralAction::NoOp
            );
        }

        #[test]
        fn a_state_transition_is_not_idempotence() {
            // A signature change on a `deleted` row is still a new tense case.
            let signature_from_deleted = facts(true, false, false, "deleted");
            let domain = StructuralDomain::new(&signature_from_deleted);
            assert!(domain.collect().tension.is_tense());
            let mut recorder = MemoryRecorder::new();
            let outcome =
                decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");
            assert!(matches!(outcome, DecisionOutcome::Task(_)));

            // A deletion on a `changed` row is a new deletion (the deleted law
            // only skips an already-`deleted` state).
            let deleted_from_changed = facts(false, false, true, "changed");
            let (outcome, _) = decide_with(&deleted_from_changed);
            assert_eq!(
                outcome.verdict().expect("verdict").conclusion.action,
                StructuralAction::MarkDeleted { stale: true }
            );
        }

        #[test]
        fn missing_anchor_is_a_law() {
            let mut facts = facts(true, false, false, "valid");
            facts.stored_anchor.clear();
            let (outcome, _) = decide_with(&facts);
            let verdict = outcome.verdict().expect("forced verdict");
            assert_eq!(verdict.conclusion.action, StructuralAction::NoOp);
            assert!(verdict
                .invariants_applied
                .iter()
                .any(|invariant| invariant.id == "missing_anchor_is_noop" && invariant.forced));
        }

        #[test]
        fn evidence_has_no_decay_access_or_momentum_facts() {
            let facts = facts(true, false, false, "valid");
            let brief = StructuralDomain::new(&facts).collect();
            for kind in [
                "memory_access",
                "decay_rate",
                "momentum_acc",
                "relevance_weight",
            ] {
                assert!(brief.fact(kind).is_none(), "{kind} must not be evidence");
            }
            for kind in [
                "memory_id",
                "kind",
                "visibility",
                "owner",
                "tier",
                "pinned",
                "stored_anchor",
                "stored_source_hash",
                "stored_source_path",
                "source_present",
                "source_anchor",
                "source_hash",
                "source_path",
                "signature_changed",
                "body_changed",
                "deleted",
                "structural_state",
                "head_oid",
                "project_name",
            ] {
                assert!(brief.fact(kind).is_some(), "{kind} is missing");
            }
        }

        #[test]
        fn the_recorder_buffers_a_deletion_reflection() {
            let facts = facts(false, false, true, "valid");
            let domain = StructuralDomain::new(&facts);
            let mut recorder = StructuralRecorder::new("proj", &facts, reflection());
            let outcome =
                decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");
            assert!(outcome.verdict().is_some());
            let envelope = recorder.take_task().expect("deletion envelope");
            assert!((envelope.momentum_acc - 1.0).abs() < f64::EPSILON);
        }

        #[test]
        fn body_change_buffers_no_reflection() {
            let facts = facts(false, true, false, "valid");
            let domain = StructuralDomain::new(&facts);
            let mut recorder = StructuralRecorder::new("proj", &facts, reflection());
            decide(&domain, DecisionPolicy::deterministic(), &mut recorder).expect("decision");
            assert!(recorder.take_task().is_none());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use ibis_db::executor::{QueryOutcome, Vars};
    use ibis_db::value::Value;
    use ibis_db::{DbError, Executor};

    use super::*;
    use crate::test_support::obj;

    #[derive(Clone)]
    struct MemoryFixture {
        id: String,
        anchor: String,
        state: String,
        status: String,
        tier: String,
        pinned: bool,
        kind: String,
        visibility: String,
        owner: String,
        source_hash: String,
        source_path: String,
        source_ids: Vec<String>,
    }

    #[derive(Clone)]
    struct SourceFixture {
        id: String,
        anchor: String,
        hash: String,
        path: String,
    }

    struct FixtureDb {
        memories: Mutex<Vec<MemoryFixture>>,
        sources: Mutex<Vec<SourceFixture>>,
        executed: Mutex<Vec<String>>,
        smart: Mutex<Vec<String>>,
        smart_vars: Mutex<Vec<Vars>>,
    }

    impl FixtureDb {
        fn new(memories: Vec<MemoryFixture>, sources: Vec<SourceFixture>) -> Arc<Self> {
            Arc::new(FixtureDb {
                memories: Mutex::new(memories),
                sources: Mutex::new(sources),
                executed: Mutex::new(Vec::new()),
                smart: Mutex::new(Vec::new()),
                smart_vars: Mutex::new(Vec::new()),
            })
        }

        fn state(&self, id: &str) -> String {
            self.memories
                .lock()
                .unwrap()
                .iter()
                .find(|memory| memory.id == id)
                .map(|memory| memory.state.clone())
                .unwrap_or_default()
        }

        fn status(&self, id: &str) -> String {
            self.memories
                .lock()
                .unwrap()
                .iter()
                .find(|memory| memory.id == id)
                .map(|memory| memory.status.clone())
                .unwrap_or_default()
        }

        fn executed(&self) -> Vec<String> {
            self.executed.lock().unwrap().clone()
        }

        fn task_creates(&self) -> Vec<(String, Vars)> {
            let smart = self.smart.lock().unwrap();
            let vars = self.smart_vars.lock().unwrap();
            smart
                .iter()
                .zip(vars.iter())
                .filter(|(sql, _)| sql.contains("CREATE task:"))
                .map(|(sql, vars)| (sql.clone(), vars.clone()))
                .collect()
        }

        fn source_lookups(&self) -> usize {
            self.smart
                .lock()
                .unwrap()
                .iter()
                .filter(|sql| sql.contains("FROM source_file WHERE id IN $ids"))
                .count()
        }
    }

    #[async_trait]
    impl Executor for FixtureDb {
        async fn execute(&self, sql: &str) -> std::result::Result<QueryOutcome, DbError> {
            self.executed.lock().unwrap().push(sql.to_string());
            if sql.contains("FROM memory WHERE status = 'current' AND provenance.source_hash") {
                let memories = self.memories.lock().unwrap();
                let rows: Vec<Value> = memories
                    .iter()
                    .filter(|memory| {
                        !memory.source_hash.is_empty()
                            && !memory.source_path.is_empty()
                            // The SQL excludes structurally `changed` rows:
                            // the structural pass owns the penalty.
                            && memory.state != "changed"
                    })
                    .map(|memory| {
                        obj(vec![
                            ("memory_id", Value::from_t(memory.id.as_str())),
                            ("source_hash", Value::from_t(memory.source_hash.as_str())),
                            ("path", Value::from_t(memory.source_path.as_str())),
                            ("pinned", Value::Bool(memory.pinned)),
                            ("memory_tier", Value::from_t(memory.tier.as_str())),
                        ])
                    })
                    .collect();
                return Ok(QueryOutcome::Single(Value::from_t(rows)));
            }
            let mut memories = self.memories.lock().unwrap();
            for memory in memories.iter_mut() {
                if !sql.contains(&memory.id) {
                    continue;
                }
                if sql.contains("structural_state = 'changed'") {
                    memory.state = "changed".to_string();
                } else if sql.contains("structural_state = 'deleted'") {
                    memory.state = "deleted".to_string();
                } else if sql.contains("structural_state = 'valid'") {
                    memory.state = "valid".to_string();
                }
                if sql.contains("status = 'stale'") {
                    memory.status = "stale".to_string();
                }
            }
            Ok(QueryOutcome::Single(Value::None))
        }

        async fn smart_query(
            &self,
            sql: &str,
            vars: Vars,
        ) -> std::result::Result<QueryOutcome, DbError> {
            self.smart.lock().unwrap().push(sql.to_string());
            self.smart_vars.lock().unwrap().push(vars);
            if sql.contains("FROM derived_from WHERE in.status = 'current'") {
                let memories = self.memories.lock().unwrap();
                let mut rows = Vec::new();
                for memory in memories
                    .iter()
                    .filter(|memory| memory.status == "current" && !memory.anchor.is_empty())
                {
                    for source_id in &memory.source_ids {
                        rows.push(obj(vec![
                            ("memory_id", Value::from_t(memory.id.as_str())),
                            ("stored_anchor", Value::from_t(memory.anchor.as_str())),
                            ("structural_state", Value::from_t(memory.state.as_str())),
                            ("memory_tier", Value::from_t(memory.tier.as_str())),
                            ("pinned", Value::Bool(memory.pinned)),
                            ("kind", Value::from_t(memory.kind.as_str())),
                            ("visibility", Value::from_t(memory.visibility.as_str())),
                            ("owner", Value::from_t(memory.owner.as_str())),
                            ("momentum_acc", Value::from_t(0.0f64)),
                            (
                                "stored_source_hash",
                                Value::from_t(memory.source_hash.as_str()),
                            ),
                            (
                                "stored_source_path",
                                Value::from_t(memory.source_path.as_str()),
                            ),
                            ("source_id", Value::from_t(source_id.as_str())),
                        ]));
                    }
                }
                return Ok(QueryOutcome::Single(Value::from_t(rows)));
            }
            if sql.contains("FROM memory WHERE status = 'current' AND anchor_hash != NONE") {
                let memories = self.memories.lock().unwrap();
                let rows: Vec<Value> = memories
                    .iter()
                    .filter(|memory| {
                        memory.status == "current"
                            && !memory.anchor.is_empty()
                            && memory.source_ids.is_empty()
                            && !memory.source_path.is_empty()
                    })
                    .map(|memory| {
                        obj(vec![
                            ("memory_id", Value::from_t(memory.id.as_str())),
                            ("stored_anchor", Value::from_t(memory.anchor.as_str())),
                            ("structural_state", Value::from_t(memory.state.as_str())),
                            ("memory_tier", Value::from_t(memory.tier.as_str())),
                            ("pinned", Value::Bool(memory.pinned)),
                            ("kind", Value::from_t(memory.kind.as_str())),
                            ("visibility", Value::from_t(memory.visibility.as_str())),
                            ("owner", Value::from_t(memory.owner.as_str())),
                            ("momentum_acc", Value::from_t(0.0f64)),
                            (
                                "stored_source_hash",
                                Value::from_t(memory.source_hash.as_str()),
                            ),
                            (
                                "stored_source_path",
                                Value::from_t(memory.source_path.as_str()),
                            ),
                        ])
                    })
                    .collect();
                return Ok(QueryOutcome::Single(Value::from_t(rows)));
            }
            if sql.contains("FROM source_file WHERE path IN $paths") {
                let sources = self.sources.lock().unwrap();
                let rows: Vec<Value> = sources
                    .iter()
                    .map(|source| {
                        obj(vec![
                            ("id", Value::from_t(source.id.as_str())),
                            ("anchor_hash", Value::from_t(source.anchor.as_str())),
                            ("hash", Value::from_t(source.hash.as_str())),
                            ("path", Value::from_t(source.path.as_str())),
                            ("rel_path", Value::from_t(source.path.as_str())),
                        ])
                    })
                    .collect();
                return Ok(QueryOutcome::Single(Value::from_t(rows)));
            }
            if sql.contains("SELECT hash FROM source_file") {
                return Ok(QueryOutcome::Single(Value::from_t(vec![obj(vec![(
                    "hash",
                    Value::from_t("current-hash"),
                )])])));
            }
            if sql.contains("FROM source_file WHERE id IN $ids") {
                let sources = self.sources.lock().unwrap();
                let rows: Vec<Value> = sources
                    .iter()
                    .map(|source| {
                        obj(vec![
                            ("id", Value::from_t(source.id.as_str())),
                            ("anchor_hash", Value::from_t(source.anchor.as_str())),
                            ("hash", Value::from_t(source.hash.as_str())),
                            ("path", Value::from_t(source.path.as_str())),
                            ("rel_path", Value::from_t(source.path.as_str())),
                        ])
                    })
                    .collect();
                return Ok(QueryOutcome::Single(Value::from_t(rows)));
            }
            Ok(QueryOutcome::Single(Value::None))
        }
    }

    fn memory(id: &str, anchor: &str, source_hash: &str, source_id: &str) -> MemoryFixture {
        MemoryFixture {
            id: format!("memory:⟨{id}⟩"),
            anchor: anchor.to_string(),
            state: String::new(),
            status: "current".to_string(),
            tier: "medium".to_string(),
            pinned: false,
            kind: "fact".to_string(),
            visibility: "team".to_string(),
            owner: "tester".to_string(),
            source_hash: source_hash.to_string(),
            source_path: format!("src/{id}.rs"),
            source_ids: vec![format!("source_file:⟨{source_id}⟩")],
        }
    }

    fn source(id: &str, anchor: &str, hash: &str) -> SourceFixture {
        SourceFixture {
            id: format!("source_file:⟨{id}⟩"),
            anchor: anchor.to_string(),
            hash: hash.to_string(),
            path: format!("src/{id}.rs"),
        }
    }

    fn service(db: Arc<FixtureDb>) -> SearchService {
        let db: Arc<dyn Executor> = db;
        SearchService::new(Some(db), None)
    }

    fn task_param(vars: &Vars, key: &str) -> String {
        let Some(Value::Object(params)) = vars.get("params") else {
            return String::new();
        };
        match params.get(key) {
            Some(Value::String(value)) => value.clone(),
            Some(other) => other.to_sql(),
            None => String::new(),
        }
    }

    #[tokio::test]
    async fn signature_change_marks_changed_and_queues_reflection() {
        let db = FixtureDb::new(
            vec![memory("m1", "anchor-old", "hash-old", "f1")],
            vec![source("f1", "anchor-new", "hash-old")],
        );
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.scanned, 1);
        assert_eq!(report.changed, 1);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.reflection_queued, 1);
        assert_eq!(db.state("memory:⟨m1⟩"), "changed");
        assert!(db.executed().iter().any(|sql| {
            sql.contains("structural_state = 'changed'") && sql.contains("memory:⟨m1⟩")
        }));
        let tasks = db.task_creates();
        assert_eq!(tasks.len(), 1);
        assert_eq!(task_param(&tasks[0].1, "mode"), "memory_reflect");
        assert_eq!(task_param(&tasks[0].1, "invariant_id"), "memory:⟨m1⟩");
        assert!(!task_param(&tasks[0].1, "cluster_id").is_empty());
    }

    #[tokio::test]
    async fn body_change_marks_changed_without_reflection() {
        let db = FixtureDb::new(
            vec![memory("m1", "anchor", "hash-old", "f1")],
            vec![source("f1", "anchor", "hash-new")],
        );
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.scanned, 1);
        assert_eq!(report.changed, 1);
        assert_eq!(report.reflection_queued, 0);
        assert_eq!(db.state("memory:⟨m1⟩"), "changed");
        assert!(db.task_creates().is_empty());
    }

    #[tokio::test]
    async fn deleted_source_marks_deleted_and_stale() {
        let db = FixtureDb::new(vec![memory("m1", "anchor", "hash", "gone")], vec![]);
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.scanned, 1);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.reflection_queued, 1);
        assert_eq!(db.state("memory:⟨m1⟩"), "deleted");
        assert_eq!(db.status("memory:⟨m1⟩"), "stale");
        assert!(db.executed().iter().any(|sql| {
            sql.contains("structural_state = 'deleted'")
                && sql.contains("status = 'stale'")
                && sql.contains("memory:⟨m1⟩")
        }));
    }

    #[tokio::test]
    async fn unrelated_file_is_noop() {
        let db = FixtureDb::new(
            vec![memory("m1", "anchor", "hash", "f1")],
            vec![source("f1", "anchor", "hash")],
        );
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.scanned, 1);
        assert_eq!(report.changed, 0);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.restored, 0);
        assert_eq!(report.reflection_queued, 0);
        assert!(db.executed().is_empty(), "no state write");
        assert!(db.task_creates().is_empty());
    }

    #[tokio::test]
    async fn multi_source_uses_the_primary_provenance_path() {
        let mut multi = memory("m1", "anchor-a", "hash-a", "f1");
        multi.source_ids.push("source_file:⟨f2⟩".to_string());
        multi.source_path = "src/f1.rs".to_string();
        let db = FixtureDb::new(
            vec![multi],
            vec![
                source("f1", "anchor-a", "hash-a"),
                source("f2", "anchor-b", "hash-b"),
            ],
        );
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.scanned, 1);
        assert_eq!(report.changed, 0, "the non-primary source is not compared");
        assert_eq!(report.deleted, 0);
        assert!(db.executed().is_empty());
    }

    #[tokio::test]
    async fn legacy_source_hash_pass_keeps_pinned_and_slow_current() {
        let mut pinned = memory("pinned", "anchor", "old-hash", "f1");
        pinned.pinned = true;
        let mut slow = memory("slow", "anchor", "old-hash", "f2");
        slow.tier = "slow".to_string();
        let medium = memory("medium", "anchor", "old-hash", "f3");
        let db = FixtureDb::new(vec![pinned, slow, medium], vec![]);

        let stale = service(db.clone())
            .refresh_stale_memories_for_repo("")
            .await
            .expect("legacy pass");

        assert_eq!(stale, 1, "only the medium row is staled");
        assert_eq!(db.status("memory:⟨medium⟩"), "stale");
        assert_eq!(db.status("memory:⟨pinned⟩"), "current");
        assert_eq!(db.status("memory:⟨slow⟩"), "current");
    }

    #[tokio::test]
    async fn legacy_source_hash_pass_skips_structurally_changed_memories() {
        let mut changed = memory("changed", "anchor", "old-hash", "f1");
        changed.state = "changed".to_string();
        let db = FixtureDb::new(vec![changed], vec![]);

        let stale = service(db.clone())
            .refresh_stale_memories_for_repo("")
            .await
            .expect("legacy pass");

        assert_eq!(stale, 0, "a changed body is a penalty, not amnesia");
        assert_eq!(db.status("memory:⟨changed⟩"), "current");
    }

    #[tokio::test]
    async fn second_run_is_idempotent() {
        let db = FixtureDb::new(
            vec![memory("m1", "anchor-old", "hash", "f1")],
            vec![source("f1", "anchor-new", "hash")],
        );
        let svc = service(db.clone());
        let first = svc
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("first");
        assert_eq!(first.changed, 1);
        assert_eq!(first.reflection_queued, 1);
        assert_eq!(db.task_creates().len(), 1);

        let second = svc
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("second");
        assert_eq!(second.changed, 0);
        assert_eq!(second.deleted, 0);
        assert_eq!(second.reflection_queued, 0);
        assert_eq!(db.task_creates().len(), 1, "no duplicate task");
    }

    #[tokio::test]
    async fn pinned_and_slow_keep_status_on_deletion() {
        let mut pinned = memory("pinned", "anchor", "hash", "gone-a");
        pinned.pinned = true;
        let mut slow = memory("slow", "anchor", "hash", "gone-b");
        slow.tier = "slow".to_string();
        let db = FixtureDb::new(vec![pinned, slow], vec![]);
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.deleted, 2);
        assert_eq!(db.state("memory:⟨pinned⟩"), "deleted");
        assert_eq!(db.state("memory:⟨slow⟩"), "deleted");
        assert_eq!(db.status("memory:⟨pinned⟩"), "current");
        assert_eq!(db.status("memory:⟨slow⟩"), "current");
        assert!(!db.executed().iter().any(|sql| {
            sql.contains("status = 'stale'")
                && (sql.contains("memory:⟨pinned⟩") || sql.contains("memory:⟨slow⟩"))
        }));
    }

    #[tokio::test]
    async fn absent_anchors_are_noops() {
        let mut unknown_memory = memory("unknown-memory", "", "hash", "f1");
        unknown_memory.state = "changed".to_string();
        let db = FixtureDb::new(
            vec![
                unknown_memory,
                memory("unknown-source", "anchor", "hash", "f2"),
            ],
            vec![source("f1", "anchor", "hash"), source("f2", "", "hash")],
        );
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.scanned, 1, "only the memory with a stored anchor");
        assert_eq!(report.changed, 0);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.reflection_queued, 0);
        assert!(db.executed().is_empty());
        assert!(db.task_creates().is_empty());
    }

    #[tokio::test]
    async fn valid_source_restores_previous_invalid_state() {
        let mut changed = memory("m1", "anchor", "hash", "f1");
        changed.state = "changed".to_string();
        let db = FixtureDb::new(vec![changed], vec![source("f1", "anchor", "hash")]);
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.restored, 1);
        assert_eq!(db.state("memory:⟨m1⟩"), "valid");
        assert_eq!(report.reflection_queued, 0);
    }

    #[tokio::test]
    async fn missing_edge_falls_back_to_provenance_path() {
        let mut deleted = memory("m1", "anchor", "hash", "unused");
        deleted.source_ids.clear();
        deleted.source_path = "gone/file.rs".to_string();
        let db = FixtureDb::new(vec![deleted], vec![]);
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.scanned, 1);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.reflection_queued, 1);
        assert_eq!(db.state("memory:⟨m1⟩"), "deleted");
        assert_eq!(db.status("memory:⟨m1⟩"), "stale");

        let mut valid = memory("m2", "anchor", "hash", "unused");
        valid.source_ids.clear();
        valid.source_path = "src/f2.rs".to_string();
        let db = FixtureDb::new(
            vec![valid],
            vec![SourceFixture {
                id: "source_file:⟨f2⟩".to_string(),
                anchor: "anchor".to_string(),
                hash: "hash".to_string(),
                path: "src/f2.rs".to_string(),
            }],
        );
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");
        assert_eq!(report.scanned, 1);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.changed, 0);
        assert!(db.executed().is_empty());
    }

    #[tokio::test]
    async fn source_lookup_is_batched_for_all_candidates() {
        let db = FixtureDb::new(
            vec![
                memory("m1", "a-old", "h1", "f1"),
                memory("m2", "b-old", "h2", "f2"),
            ],
            vec![source("f1", "a-new", "h1"), source("f2", "b-new", "h2")],
        );
        let report = service(db.clone())
            .refresh_structural_memories_for_repo("", "proj")
            .await
            .expect("pass");

        assert_eq!(report.scanned, 2);
        assert_eq!(report.changed, 2);
        assert_eq!(db.source_lookups(), 1, "one batch source read, no N+1");
    }
}
