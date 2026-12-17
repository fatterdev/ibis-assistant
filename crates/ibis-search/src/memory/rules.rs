//! Rule memories: store + list team rules.
//!
//! Port delta (F-002): interpolated title/content/owner/branch through
//! `db.EscapeSQL`; the Rust port binds every content-bearing value.

use ibis_db::value::Value;

use super::{
    bind, repo_record_id, temporal::memory_currentness_sql, Bindings, Memory, TABLE_MEMORY,
};
use crate::error::{Result, SearchError};
use crate::rows;
use crate::search::SearchService;

impl SearchService {
    /// Creates a current team-visible rule memory. Returns
    /// the created record id.
    // Argument list mirrors the original MCP tool surface 1:1 (see kdiff note).
    #[allow(clippy::too_many_arguments)]
    pub async fn store_rule(
        &self,
        actor_ctx: &crate::ActorContext,
        project_name: &str,
        title: &str,
        content: &str,
        tags: &[String],
        branch: &str,
        owner: &str,
    ) -> Result<String> {
        let db = self.require_db()?;
        if content.trim().is_empty() {
            return Err(SearchError::other("rule content is required"));
        }
        if project_name.trim().is_empty() {
            return Err(SearchError::other("project_name is required"));
        }
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| SearchError::Embedding("AI provider not configured".into()))?;
        let vec = ai
            .embed_text(content)
            .await
            .map_err(|e| SearchError::wrap("embedding failed", e))?;

        let actor = actor_ctx.resolve_actor(owner);
        // WQ-13 B6: a rule belongs to an assigned repo.
        let Some(repo_id) = repo_record_id(project_name)? else {
            return Err(SearchError::other("project_name is required"));
        };
        let id = new_rule_memory_id();
        let bindings: Bindings = vec![
            ("title".into(), Value::from_t(title)),
            ("content".into(), Value::from_t(content)),
            ("owner".into(), Value::from_t(actor.as_str())),
            (
                "tags".into(),
                Value::from_t(
                    tags.iter()
                        .map(|t| Value::from_t(t.as_str()))
                        .collect::<Vec<Value>>(),
                ),
            ),
            ("branch".into(), Value::from_t(branch)),
            ("embedding".into(), crate::commit_meaning::vec_value(&vec)),
        ];
        // WQ-9 T5.3-R1: the repo endpoint is ensured once per process outside
        // the transaction; the transaction never writes the shared `repo` row.
        // WQ-13 B6.1: ownership is the scalar `project` field.
        self.ensure_repo_row(&repo_id, project_name).await?;
        let mut query = format!("BEGIN TRANSACTION;\nLET $mem = CREATE {id} SET kind = 'rule', title = $title, content = $content, status = 'current', confidence = 0.7, visibility = 'team', owner = $owner, tags = $tags, branch = $branch, project = {repo_id}, memory_tier = 'slow', pinned = true, decay_rate = 0.002, valid_from = time::now(), embedding = $embedding, created_at = time::now(), updated_at = time::now();\n");
        query.push_str("COMMIT TRANSACTION;");
        db.smart_query(&query, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("store rule: {e}")))?;
        Ok(id)
    }

    /// Returns current team-visible rules. Empty queries use deterministic
    /// recency ordering; non-empty queries use semantic memory search
    ///
    pub async fn get_rules(
        &self,
        project_name: &str,
        query: &str,
        tags: &[String],
        limit: usize,
    ) -> Result<Vec<Memory>> {
        let mut limit = limit;
        if limit == 0 {
            limit = 50;
        }
        if !query.trim().is_empty() {
            return self
                .search_memory(
                    &crate::ActorContext::LOCAL,
                    super::MemorySearchParams {
                        project_name: project_name.to_string(),
                        query: query.to_string(),
                        kinds: vec!["rule".to_string()],
                        status: "current".to_string(),
                        visibility: "team".to_string(),
                        tags: tags.to_vec(),
                        details: serde_json::Map::new(),
                        review: "default".to_string(),
                        limit,
                        actor: String::new(),
                        ..Default::default()
                    },
                )
                .await;
        }
        let db = self.require_db()?;

        let mut where_parts = vec![
            "kind IN ['rule']".to_string(),
            memory_currentness_sql(),
            "visibility = 'team'".to_string(),
        ];
        if let Some(predicate) = super::details::ReviewFilter::Default.sql() {
            where_parts.push(predicate.to_string());
        }
        let mut bindings: Bindings = Vec::new();
        let project = project_name.trim();
        // WQ-13 B6: a display name is not an identity; it selects no rules.
        let repo_id = match repo_record_id(project) {
            Ok(id) => id,
            Err(_) => return Ok(Vec::new()),
        };
        if let Some(repo_id) = repo_id {
            where_parts.push(super::memory_scope_union_sql("", &repo_id, false));
        }
        let clean_tags = super::non_empty_strings(tags);
        if !clean_tags.is_empty() {
            where_parts.push("tags CONTAINSANY $tags".to_string());
            bindings.push((
                "tags".into(),
                Value::from_t(
                    clean_tags
                        .iter()
                        .map(|t| Value::from_t(t.as_str()))
                        .collect::<Vec<Value>>(),
                ),
            ));
        }
        let sql = format!(
            "SELECT * FROM {TABLE_MEMORY} WHERE {} ORDER BY updated_at DESC LIMIT {limit};",
            where_parts.join(" AND ")
        );
        let outcome = db
            .smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("get rules: {e}")))?;
        Ok(
            super::memories_from_rows(&rows::normalize_rows(&outcome).unwrap_or_default())
                .into_iter()
                .filter(|memory| super::details::ReviewFilter::Default.keeps(&memory.details))
                .collect(),
        )
    }
}

/// `newRuleMemoryID: random `memory:⟨rule_<16 hex bytes>⟩` (crypto/rand;
/// the uuid crate's v4 generator is the Rust OS-CSPRNG source here).
fn new_rule_memory_id() -> String {
    let random = *uuid::Uuid::new_v4().as_bytes();
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    ibis_db::ids::format_record_id(TABLE_MEMORY, &format!("rule_{hex}"))
}
