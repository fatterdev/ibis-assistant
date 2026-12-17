//! Ask at-ref: answers under the world slice at ref
//! R (git-indexed the world-state spec — honest retrieval contract):
//!
//! - claims: vector search over git-bound candidates, filtered by
//!   HOLDAt(m,R) which wins over Oct `status=current` for historical refs;
//! - Δ commit_chunk: semantic changelog hits, noise-filtered to commits
//!   reachable from R (AncestorSet);
//! - reasoning: HEAD-contract utility signal (not git-bound);
//! - code: HEAD embeddings ∩ tree(R) path filter + git-show bodies
//!   (HEAD bytes must never masquerade as bytes at R).
//!
//! Every returned hit carries `as_of_ref`; commit_chunk hits are never
//! `is_current`. The embedding binds as `$vec` and the actor as `$actor`
//! (F-002).

use super::ancestry::{ancestor_set_for, row_score};
use crate::error::{Result, SearchError};
use crate::memory::claim_tree::cap_at_ref_results;
use crate::memory::temporal::ask_memory_visibility_sql;
use crate::rows;
use crate::search::SearchService;
use crate::search::{ContextData, SearchResult};
use crate::ActorContext;

/// One record id as a bindable value (`memory:⟨key⟩` → `Value::RecordId`).
fn scope_id_value(id: &str) -> Option<ibis_db::value::Value> {
    let id = id.trim();
    let (table, key) = id.split_once(':')?;
    let key = key
        .trim()
        .trim_start_matches('⟨')
        .trim_end_matches('⟩')
        .trim();
    if table.is_empty() || key.is_empty() {
        return None;
    }
    Some(ibis_db::value::Value::RecordId(
        ibis_db::value::RecordId::new(table, key),
    ))
}

impl SearchService {
    /// Answers under the world slice at ref R.
    pub async fn ask_project_at_ref(
        &self,
        actor_ctx: &ActorContext,
        query: &str,
        project_name: &str,
        repo_path: &str,
        at_ref: &str,
        actor: &str,
    ) -> Result<Vec<SearchResult>> {
        if self.git_anchors.is_none() {
            return Err(SearchError::other(
                "ask at_ref requires the git anchor source",
            ));
        }
        if repo_path.trim().is_empty() {
            return Err(SearchError::other(
                "ask at_ref requires a resolvable repo path",
            ));
        }
        let ancestors = ancestor_set_for(self, repo_path, at_ref).await?;
        // Clone-only degraded mode (the claim-store addendum): with no
        // SurrealDB the git-native channels still answer — claims parsed
        // from .ibis/claims/ at tree(R) (stubs title-only) and exact-path
        // code bytes at R. Vector channels are DB-bound and are skipped.
        if self.db.is_none() {
            return self
                .ask_project_at_ref_clone_only(query, repo_path, &ancestors)
                .await;
        }
        let db = self.db.as_ref().expect("checked above");
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| SearchError::Embedding("AI provider not configured".into()))?;
        // A4: the at-ref ask inherits the symbol-variant expansion on its
        // semantic channels (claims/commit_chunk/reasoning/code) and never on
        // the exact-path branch. The shared helper keeps cost/fail-open
        // semantics identical to `ask_project`.
        let (_, entities) = crate::retrieval_boost::tokenize_query(query);
        let linked_symbols =
            crate::retrieval_boost::resolve_linked_symbols(self.db.as_ref(), &entities).await;
        let vecs = self.query_embeddings(ai, query, &linked_symbols).await?;

        let window = self
            .candidate_window
            .max(crate::search::VECTOR_CHANNEL_LIMIT);
        let trusted_actor = actor_ctx.resolve_trusted_actor(actor);
        let mut results: Vec<SearchResult> = Vec::with_capacity(15);

        // Claims channel: HOLDAt wins over Oct status for historical refs.
        // A4: one pass per embedding, max score per row.
        let (vis_sql, vis_bindings) = ask_memory_visibility_sql(&trusted_actor);
        let mut claims_where =
            format!("embedding != NONE AND introduced_in_oid != NONE AND {vis_sql}");
        // WQ-13 B4: the claims channel reads the repo scope union. The graph
        // predicate cannot ride the DiskANN statement, so the scope set
        // resolves first (indexed `member_of`/`scope`) and the vector query
        // filters on the bound id set.
        let project = project_name.trim();
        // WQ-13 B6: an unresolved display name selects no claims.
        let project_repo_id = match super::repo_record_id(project) {
            Ok(id) => id,
            Err(_) => return Ok(Vec::new()),
        };
        let scope_ids: Option<Vec<ibis_db::value::Value>> = if let Some(repo_id) = project_repo_id {
            let scope_sql = format!(
                "SELECT VALUE id FROM memory WHERE {};",
                super::memory_scope_union_sql("", &repo_id, false)
            );
            let scope_outcome = db
                .execute(&scope_sql)
                .await
                .map_err(|e| SearchError::other(format!("ask at_ref scope set: {e}")))?;
            // WQ-13 B6: the scope set binds **record ids**, not strings —
            // SurrealDB 4 does not coerce a string in `id IN $scope_ids`.
            let ids: Vec<ibis_db::value::Value> = rows::normalize_rows(&scope_outcome)
                .unwrap_or_default()
                .iter()
                .map(rows::record_id)
                .filter_map(|id| scope_id_value(&id))
                .collect();
            Some(ids)
        } else {
            None
        };
        if scope_ids.is_some() {
            claims_where.push_str(" AND id IN $scope_ids");
        }
        let sql = format!(
            "SELECT id, content, status, kind, visibility, owner, introduced_in_oid, invalidated_at_oid, duration::days(time::now() - created_at) as age_days, vector::similarity::cosine(embedding, $vec) as score FROM memory WHERE {claims_where} ORDER BY vector::distance::cosine(embedding, $vec) LIMIT {window};"
        );
        let mut claim_rows: Vec<SearchResult> = Vec::new();
        let mut claim_index: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for vec in &vecs {
            let mut claims_vars = ibis_db::executor::Vars::new();
            for (k, v) in &vis_bindings {
                claims_vars.insert(k.clone(), v.clone());
            }
            if let Some(ids) = &scope_ids {
                claims_vars.insert(
                    "scope_ids".into(),
                    ibis_db::value::Value::from_t(ids.clone()),
                );
            }
            claims_vars.insert("vec".into(), crate::commit_meaning::vec_value(vec));
            let outcome = db
                .smart_query(&sql, claims_vars)
                .await
                .map_err(|e| SearchError::other(format!("vector search failed on memory: {e}")))?;
            for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
                let introduced_in = rows::scalar_string(rows::field(row, "introduced_in_oid"))
                    .trim()
                    .to_string();
                let invalidated_at = rows::scalar_string(rows::field(row, "invalidated_at_oid"))
                    .trim()
                    .to_string();
                if !ibis_git::hold_at(&introduced_in, &invalidated_at, Some(&ancestors)) {
                    continue;
                }
                // Defense in depth: personal claims never surface without
                // their owner, even if the SQL visibility clause is bypassed
                // (the world-state spec).
                let visibility = rows::scalar_string(rows::field(row, "visibility"))
                    .trim()
                    .to_string();
                let owner = rows::scalar_string(rows::field(row, "owner"))
                    .trim()
                    .to_string();
                if visibility == "personal" && owner != trusted_actor {
                    continue;
                }
                merge_result_max(
                    &mut claim_rows,
                    &mut claim_index,
                    SearchResult {
                        id: rows::record_id(rows::field(row, "id")),
                        content: rows::scalar_string(rows::field(row, "content")),
                        score: crate::search::apply_temporal_decay(
                            row_score(rows::field(row, "score")),
                            rows::numeric_float_opt(rows::field(row, "age_days")),
                        ),
                        is_current: false,
                        source_kind: super::TABLE_MEMORY.to_string(),
                        status: rows::scalar_string(rows::field(row, "status")),
                        kind: rows::scalar_string(rows::field(row, "kind")),
                        as_of_ref: ancestors.ref_oid().to_string(),
                        context: ContextData::default(),
                        ..Default::default()
                    },
                );
            }
        }
        claim_rows.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.extend(claim_rows);

        // Claim store 4d union: tree(ref) claim files join the claims
        // channel — catches git-owned claims whose rows lack embeddings;
        // unranked, deduped against vector hits, with reserved slots at the
        // shared result cap.
        results = self
            .merge_tree_claims_into_ask_ref(repo_path, ancestors.ref_oid(), &trusted_actor, results)
            .await?;

        // Δ commit_chunk channel: changelog hits reachable from R only.
        // A4: one pass per embedding, max score per row.
        let sql = crate::commit_meaning::commit_chunk_ask_query(window);
        let mut commit_rows: Vec<SearchResult> = Vec::new();
        let mut commit_index: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for vec in &vecs {
            let mut vars = ibis_db::executor::Vars::new();
            vars.insert("vec".into(), crate::commit_meaning::vec_value(vec));
            let outcome = db.smart_query(&sql, vars).await.map_err(|e| {
                SearchError::other(format!("vector search failed on commit_chunk: {e}"))
            })?;
            for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
                let commit_hash = rows::scalar_string(rows::field(row, "commit_hash"))
                    .trim()
                    .to_string();
                if !commit_hash.is_empty() && !ancestors.contains(&commit_hash) {
                    // Commits on divergent lines or after R are noise in an
                    // as_of ask.
                    continue;
                }
                merge_result_max(
                    &mut commit_rows,
                    &mut commit_index,
                    SearchResult {
                        id: rows::record_id(rows::field(row, "id")),
                        content: crate::commit_meaning::truncate_commit_meaning(
                            &rows::scalar_string(rows::field(row, "content")),
                        ),
                        score: crate::search::apply_temporal_decay(
                            row_score(rows::field(row, "score")),
                            rows::numeric_float_opt(rows::field(row, "age_days")),
                        ),
                        is_current: false,
                        source_kind: "commit_chunk".to_string(),
                        commit_hash,
                        as_of_ref: ancestors.ref_oid().to_string(),
                        context: ContextData::default(),
                        ..Default::default()
                    },
                );
            }
        }
        commit_rows.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.extend(commit_rows);

        // Reasoning channel: HEAD-contract utility signal (not git-bound).
        // A4: one pass per embedding, max score per row.
        let sql = format!(
            "SELECT id, NONE as path, string::concat(question OR '', '\n', outcome OR '') as content, NONE as hash, NONE as current_hash, NONE as age_days, vector::similarity::cosine(embedding, $vec) as score FROM reasoning WHERE embedding != NONE ORDER BY vector::distance::cosine(embedding, $vec) LIMIT {window};"
        );
        let mut reasoning_rows: Vec<SearchResult> = Vec::new();
        let mut reasoning_index: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for vec in &vecs {
            let mut vars = ibis_db::executor::Vars::new();
            vars.insert("vec".into(), crate::commit_meaning::vec_value(vec));
            let outcome = db.smart_query(&sql, vars).await.map_err(|e| {
                SearchError::other(format!("vector search failed on reasoning: {e}"))
            })?;
            for row in rows::object_rows(&rows::normalize_rows(&outcome).unwrap_or_default()) {
                merge_result_max(
                    &mut reasoning_rows,
                    &mut reasoning_index,
                    SearchResult {
                        id: rows::record_id(rows::field(row, "id")),
                        content: rows::scalar_string(rows::field(row, "content")),
                        score: crate::search::apply_temporal_decay(
                            row_score(rows::field(row, "score")),
                            rows::numeric_float_opt(rows::field(row, "age_days")),
                        ),
                        is_current: true,
                        source_kind: "reasoning".to_string(),
                        as_of_ref: ancestors.ref_oid().to_string(),
                        context: ContextData::default(),
                        ..Default::default()
                    },
                );
            }
        }
        reasoning_rows.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.extend(reasoning_rows);

        // Code channel (phase 3d): honest hybrid — HEAD embeddings ∩ tree(R)
        // paths, bodies replaced by bytes at R via git show
        // (the world-state spec). A4: semantic passes only; the exact-path
        // branch runs once and is never expanded.
        let code_results = self
            .as_of_code_semantic_multi(query, &vecs, repo_path, ancestors.ref_oid())
            .await?;
        results.extend(code_results);

        // Shared result cap with reserved claim_file slots (claim store 4d
        // parking list): tree claims must not be evicted by a full ranked
        // board.
        Ok(cap_at_ref_results(results))
    }

    /// Serves the git-native channels when SurrealDB is unreachable
    /// (the claim-store addendum): claims parsed from `.ibis/claims/` at
    /// tree(R) — team claims fully readable from the file, personal stubs
    /// title-only — plus the exact-path code channel, which is DB-free by
    /// design (the world-state spec). Vector channels stay DB-bound:
    /// degraded reads remain honest about what git alone can answer
    ///
    pub(crate) async fn ask_project_at_ref_clone_only(
        &self,
        query: &str,
        repo_path: &str,
        ancestors: &ibis_git::AncestorSet,
    ) -> Result<Vec<SearchResult>> {
        let reference = ancestors.ref_oid().to_string();
        let tree_claims = self
            .tree_claim_files(repo_path, &reference)
            .await
            .map_err(|e| SearchError::other(format!("parse claim store at {reference}: {e}")))?;
        let mut results: Vec<SearchResult> = Vec::with_capacity(tree_claims.len() + 1);
        let mut seen: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        for tc in &tree_claims {
            let record_id = Self::tree_claim_record_id(&tc.claim);
            if record_id.is_empty() || seen.contains_key(&record_id) {
                continue;
            }
            seen.insert(record_id.clone(), true);
            let entry = self.tree_claim_as_of(repo_path, tc, "", "").await;
            let Some(entry) = entry else {
                continue;
            };
            results.push(super::claim_tree::claim_file_result(
                &record_id, tc, &entry, &reference,
            ));
        }
        let exact_path = query.trim();
        if !exact_path.is_empty() {
            // Blob membership guard (same contract as the DB-backed exact
            // channel): `ls-tree -r` lists files only, so a directory query
            // must not surface the tree listing as code bytes.
            if let Some(anchors) = &self.git_anchors {
                if let Ok(tree_paths) = anchors.list_tree(repo_path, &reference).await {
                    if tree_paths.iter().any(|p| p == exact_path) {
                        if let Ok((content, true)) = self
                            .cached_file_at_ref(repo_path, &reference, exact_path)
                            .await
                        {
                            results.push(SearchResult {
                                path: exact_path.to_string(),
                                score: 1.0,
                                is_current: false,
                                source_kind: "file_chunk".to_string(),
                                as_of_ref: reference.clone(),
                                content_source: "git_show".to_string(),
                                content,
                                context: ContextData::default(),
                                ..Default::default()
                            });
                        }
                    }
                }
            }
        }
        Ok(results)
    }
}

/// A4: per-row max merge across embedding passes (one entry per id; a weaker
/// pass never demotes, a variant-only row joins). Mirrors
/// `search::merge_channel_pass` for `SearchResult`.
fn merge_result_max(
    rows: &mut Vec<SearchResult>,
    index: &mut std::collections::HashMap<String, usize>,
    incoming: SearchResult,
) {
    match index.get(&incoming.id) {
        Some(&i) => {
            if incoming.score > rows[i].score {
                rows[i].score = incoming.score;
            }
        }
        None => {
            index.insert(incoming.id.clone(), rows.len());
            rows.push(incoming);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{obj, rows_of, FakeAI, FakeAnchors, FakeDb};
    use ibis_ai::AIProvider;
    use ibis_db::value::Value;
    use ibis_db::Executor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn claim_row() -> Value {
        obj(vec![
            ("id", Value::from_t("memory:m1")),
            ("content", Value::from_t("price calculator logic")),
            ("status", Value::from_t("current")),
            ("kind", Value::from_t("decision")),
            ("visibility", Value::from_t("team")),
            ("owner", Value::from_t("")),
            ("introduced_in_oid", Value::from_t("c1")),
            ("invalidated_at_oid", Value::None),
            ("age_days", Value::from_t(0.0f64)),
            ("score", Value::from_t(0.9f64)),
        ])
    }

    fn fake_estate() -> Arc<FakeDb> {
        Arc::new(FakeDb::new(vec![
            ("FROM memory WHERE", rows_of(vec![claim_row()])),
            ("IN $names", rows_of(vec![])),
            (
                "CONTAINS",
                rows_of(vec![obj(vec![(
                    "name",
                    Value::from_t("PriceCalculatorService"),
                )])]),
            ),
            ("FROM commit_chunk", rows_of(vec![])),
            ("FROM reasoning", rows_of(vec![])),
            ("FROM file_chunk", rows_of(vec![])),
        ]))
    }

    fn service_with(fake: Arc<FakeDb>, embed_calls: Arc<AtomicUsize>) -> SearchService {
        let ai: Arc<dyn AIProvider> = Arc::new(FakeAI {
            embed: Some(Box::new(move |_text: &str| {
                embed_calls.fetch_add(1, Ordering::SeqCst);
                vec![0.1, 0.2, 0.3]
            })),
            generate: None,
        });
        let mut svc = SearchService::new(Some(fake as Arc<dyn Executor>), Some(ai));
        let anchors = FakeAnchors::with_head("c1");
        *anchors.ancestors.lock().unwrap() = [("c1".to_string(), vec!["c1".to_string()])]
            .into_iter()
            .collect();
        svc.git_anchors = Some(anchors as Arc<dyn ibis_git::GitAnchorSource>);
        svc
    }

    #[tokio::test]
    async fn ask_ref_query_expansion_runs_second_semantic_pass() {
        let fake = fake_estate();
        let embed_calls = Arc::new(AtomicUsize::new(0));
        let svc = service_with(fake.clone(), embed_calls.clone());
        let results = svc
            .ask_project_at_ref(
                &ActorContext::LOCAL,
                "price calculator rounding",
                "repo:⟨proj⟩",
                "/repo",
                "c1",
                "",
            )
            .await
            .expect("ask at ref");
        assert_eq!(
            embed_calls.load(Ordering::SeqCst),
            2,
            "fuzzy link resolves the symbol and embeds primary + variant"
        );
        let claims_passes = fake
            .smart_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|q| q.contains("FROM memory WHERE"))
            .count();
        assert_eq!(claims_passes, 2, "claims channel runs both passes");
        assert!(
            results.iter().any(|r| r.id == "memory:m1"),
            "merged board keeps the claim"
        );
    }

    #[tokio::test]
    async fn ask_ref_query_expansion_off_keeps_single_pass() {
        let fake = fake_estate();
        let embed_calls = Arc::new(AtomicUsize::new(0));
        let mut svc = service_with(fake.clone(), embed_calls.clone());
        svc.query_expansion = crate::retrieval_boost::QueryExpansionMode::Off;
        let results = svc
            .ask_project_at_ref(
                &ActorContext::LOCAL,
                "price calculator rounding",
                "repo:⟨proj⟩",
                "/repo",
                "c1",
                "",
            )
            .await
            .expect("ask at ref");
        assert_eq!(
            embed_calls.load(Ordering::SeqCst),
            1,
            "off mode never embeds the variant"
        );
        let claims_passes = fake
            .smart_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|q| q.contains("FROM memory WHERE"))
            .count();
        assert_eq!(claims_passes, 1);
        assert!(results.iter().any(|r| r.id == "memory:m1"));
    }
}
