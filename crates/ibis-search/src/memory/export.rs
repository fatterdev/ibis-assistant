//! Memory export: structured items + optional
//! markdown rendering; also backs the `.ibis/memory` projection.

use sha2::{Digest, Sha256};

use super::{bind, first_non_empty, memory_from_row, repo_record_id, Memory, TABLE_MEMORY};
use crate::error::{Result, SearchError};
use crate::rows;
use crate::search::SearchService;

/// Export/projection filter arguments.
#[derive(Debug, Clone, Default)]
pub struct MemoryExportParams {
    pub project_name: String,
    pub kind: String,
    pub status: String,
    /// Default team (never dumps other owners' personal rows).
    pub visibility: String,
    /// "json" (default) | "markdown".
    pub format: String,
    /// WQ-9 T4.2: include the dynamics block (tier/pin/decay/surprise) in the
    /// export so `memory_import(include_dynamics=true)` can preserve it.
    pub include_dynamics: bool,
    pub actor: String,
}

impl SearchService {
    /// Returns matching memories as structured items and, when
    /// `format == "markdown"`, a rendered markdown document (one section per
    /// memory).
    ///
    /// Visibility defaults to team so exports and projections never include
    /// other owners' personal memories. Callers may pass
    /// `visibility=personal|all` together with a trusted actor to include
    /// their own personal rows.
    pub async fn memory_export(
        &self,
        actor_ctx: &crate::ActorContext,
        params: &MemoryExportParams,
    ) -> Result<(Vec<Memory>, String)> {
        let db = self.require_db()?;
        let mut status = params.status.trim().to_string();
        if status.is_empty() {
            status = "current".to_string();
        }
        let mut visibility = params.visibility.trim().to_string();
        if visibility.is_empty() {
            visibility = "team".to_string();
        }
        let (vis_filter, mut bindings) = super::memory_visibility_filter(
            &visibility,
            &actor_ctx.resolve_trusted_actor(&params.actor),
        )?;
        let mut where_parts = vec![
            "status = $status".to_string(),
            vis_filter,
            // C8 §4.6: derived observations are excluded from exports and the
            // `.ibis/memory` projection — an observation without its evidence
            // graph is meaningless, and an import would recreate it writable
            // (`memory_import` does not copy `store`).
            "(store = NONE OR store != 'derived')".to_string(),
        ];
        bindings.push((
            "status".into(),
            ibis_db::value::Value::from_t(status.as_str()),
        ));
        let kind = params.kind.trim();
        if !kind.is_empty() {
            where_parts.push("kind = $kind".to_string());
            bindings.push(("kind".into(), ibis_db::value::Value::from_t(kind)));
        }
        // WQ-13 B6: an unresolved display name exports nothing (never the
        // whole store).
        let repo_id = match repo_record_id(&params.project_name) {
            Ok(id) => id,
            Err(_) => return Ok((Vec::new(), String::new())),
        };
        if let Some(repo_id) = repo_id {
            where_parts.push(format!("project = {repo_id}"));
        }
        let dynamics_select = if params.include_dynamics {
            ", memory_tier, surprise_score, residual_surprise, momentum_acc, relevance_weight, \
             decay_rate, access_count, last_accessed_at, pinned, structural_state, promotion_score"
        } else {
            ""
        };
        let sql = format!(
            "SELECT id, kind, title, content, status, confidence, visibility, owner, tags, branch, created_at, updated_at, details, provenance.source_hash AS source_hash{dynamics_select} FROM {TABLE_MEMORY} WHERE {} ORDER BY updated_at DESC;",
            where_parts.join(" AND ")
        );
        let outcome = db
            .smart_query(&sql, bind(bindings))
            .await
            .map_err(|e| SearchError::other(format!("memory export failed: {e}")))?;
        let mut items =
            memories_from_export_rows(&rows::normalize_rows(&outcome).unwrap_or_default());
        for item in items.iter_mut() {
            if item.source_hash.trim().is_empty() && !item.content.trim().is_empty() {
                item.source_hash = memory_content_hash(&item.content);
            }
        }

        if !params
            .format
            .trim()
            .to_lowercase()
            .eq_ignore_ascii_case("markdown")
        {
            return Ok((items, String::new()));
        }
        let markdown = render_memory_markdown(&items);
        Ok((items, markdown))
    }
}

/// `memoriesFromExportRows: tolerant decode + `source_hash` pickup.
pub(crate) fn memories_from_export_rows(rows_values: &[ibis_db::value::Value]) -> Vec<Memory> {
    rows::object_rows(rows_values)
        .iter()
        .map(|row| {
            let mut m = memory_from_row(row);
            let hash = rows::scalar_string(rows::field(row, "source_hash"));
            if !hash.trim().is_empty() {
                m.source_hash = hash;
            }
            m
        })
        .collect()
}

/// `renderMemoryMarkdown.
pub(crate) fn render_memory_markdown(items: &[Memory]) -> String {
    let mut out = String::new();
    for m in items {
        out.push_str(&format!("## {}\n\n", first_non_empty(&[&m.title, &m.id])));
        out.push_str(&format!(
            "- kind: {}\n- status: {}\n- id: {}\n\n",
            m.kind, m.status, m.id
        ));
        out.push_str(&m.content);
        out.push_str("\n\n");
    }
    out
}

/// `memoryContentHash: `sha256:<hex>` of the content body.
pub(crate) fn memory_content_hash(content: &str) -> String {
    let sum = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(sum.len() * 2);
    for byte in sum {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("sha256:{hex}")
}
