//! The RAFT self-optimization loop.

use std::sync::Arc;

use ibis_ai::{types::GenerationConfig, AIProvider};
use ibis_db::executor::Executor;
use ibis_db::value::{SurrealValue, Value};
use ibis_search::search::SearchService;

use crate::store::DbCostStore;

/// The maximum snippet bytes fed to the QA-generation prompt
/// (`GenerateSyntheticQA 3000-char truncation).
const MAX_QA_SNIPPET: usize = 3000;

/// D10 per-task routing: synthetic QA generation is a tier-S local task
/// (cloud fallback preserved by the `local:` base).
const RAFT_QA_ROUTE_HINT: &str = "local:S";

/// Resolves (working repo root, anchor_mode) for a project so consolidated
/// git-eligible claims can be committed to `.ibis/claims/` (claim store 4b).
/// `None` keeps consolidation Surreal-only.
pub type WorkspaceResolver = Arc<dyn Fn(&str) -> (String, String) + Send + Sync>;

/// Manages the Retrieval-Augmented Fine-Tuning (RAFT) self-optimization loop
/// and the sleeptime memory-consolidation pass.
pub struct Optimizer {
    pub db: Option<Arc<dyn Executor>>,
    pub ai: Option<Arc<dyn AIProvider>>,
    pub search: Option<Arc<SearchService>>,

    /// Optional project → (repo root, anchor mode) resolver (claim store 4b).
    pub workspace: Option<WorkspaceResolver>,
    /// Minimum cosine similarity for consolidation duplicate candidates (C9):
    /// set from `ai.consolidation.dup_similarity_min` by the daemon, or the
    /// `DUP_SIMILARITY_MIN` default when unset.
    pub dup_similarity_min: f64,
    /// Per-kind details enforcement (C7): set from
    /// `memory.schema_enforcement`; `warn` accepts a partial `details`,
    /// `strict` rejects it and retries the distillation once.
    pub schema_enforcement: ibis_search::memory::details::SchemaEnforcement,
    /// D11 shadow mode: compute the bounded `is_noise` decision alongside the
    /// generative verdict and log it without changing behavior. Set from
    /// `ai.decide.shadow` by the server (product default true); the bare
    /// constructor stays off so library callers opt in.
    pub decide_shadow: bool,
    /// C8: derived-observation settings (`ai.observations`), resolved by the
    /// server wiring (product default on since WQ-12 T0.1); the bare
    /// constructor explicitly disables both the ingest hook and the synthesis
    /// pass so library callers/tests opt in.
    pub observations: ibis_search::memory::observations::ObservationSettings,
    /// WQ-9 T2.5: effective embedding dimension of the store (WQ-8), used by
    /// the reflection pass to decode `memory_cluster` slots. Never the 768
    /// constant.
    pub embedding_dimensions: usize,
}

impl Optimizer {
    /// `NewOptimizer. `search` is the memory service; when `None` the
    /// consolidation pass builds one over the same db/ai ( constructed
    /// `&search.Service{DB, AI}` inline).
    pub fn new(
        db: Option<Arc<dyn Executor>>,
        ai: Option<Arc<dyn AIProvider>>,
        search: Option<Arc<SearchService>>,
    ) -> Self {
        Optimizer {
            db,
            ai,
            search,
            workspace: None,
            dup_similarity_min: crate::memory_consolidate::DUP_SIMILARITY_MIN,
            schema_enforcement: ibis_search::memory::details::SchemaEnforcement::default(),
            decide_shadow: false,
            // Bare constructor = neutral: the server overrides this from
            // `ai.observations` (default on since WQ-12 T0.1).
            observations: ibis_search::memory::observations::ObservationSettings {
                enabled: false,
                ..Default::default()
            },
            embedding_dimensions: ibis_db::schema::EMBEDDING_DIMENSION,
        }
    }

    /// `GenerateSyntheticQA uses the LLM to create a question that the
    /// given code chunk answers.
    pub async fn generate_synthetic_qa(&self, chunk_content: &str) -> Result<String, String> {
        let ai = self
            .ai
            .as_ref()
            .ok_or_else(|| "AI provider not configured".to_string())?;
        // Truncate the chunk if too large to avoid token waste.
        let mut snippet = chunk_content.to_string();
        if snippet.chars().count() > MAX_QA_SNIPPET {
            let truncated: String = snippet.chars().take(MAX_QA_SNIPPET).collect();
            snippet = format!("{truncated}...(truncated)");
        }

        let prompt = format!(
            "You are a technical examiner.\nI will provide a code snippet. Your task is to generate a specific, technical question that a developer would ask, which is uniquely answered by this snippet.\nThe question should not mention the file name or variable names directly unless they are critical concepts.\n\nSNIPPET:\n{snippet}\n\nOUTPUT FORMAT:\nQUESTION: <your question>\n"
        );

        let contents = [ibis_ai::Content {
            role: "user".to_string(),
            parts: vec![ibis_ai::Part { text: prompt }],
        }];
        let resp = ai
            .generate_content(
                &contents,
                GenerationConfig {
                    temperature: 0.7,
                    route_hint: RAFT_QA_ROUTE_HINT.to_string(),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())?;

        if let Some(usage) = &resp.usage_metadata {
            if let Some(db) = &self.db {
                let tracker = ibis_ai::CostTracker::new(Some(
                    Arc::new(DbCostStore(db.clone())) as Arc<dyn ibis_ai::CostStore>
                ));
                // WQ-8 R1: per-endpoint pricing; `None` = blended rate.
                tracker
                    .record_usage_with_hint(
                        "system:optimizer_raft",
                        usage.prompt_token_count.max(0) as u64,
                        usage.candidates_token_count.max(0) as u64,
                        usage.cached_tokens(),
                        ai.reasoning_cost_hint().as_ref(),
                    )
                    .await;
            }
        }

        let text: String = resp.content.parts.iter().map(|p| p.text.as_str()).collect();

        // Parse.
        if let Some(idx) = text.find("QUESTION:") {
            let after = &text[idx + "QUESTION:".len()..];
            return Ok(after.trim().to_string());
        }
        Ok(text.trim().to_string())
    }

    /// `EvaluateRetrieval: runs a search and scores the expected chunk by
    /// rank (1.0 for top 1, 0.5 for top 2, …); 0 when absent.
    pub async fn evaluate_retrieval(
        &self,
        question: &str,
        expected_chunk_id: &str,
    ) -> Result<f64, String> {
        let service = self
            .search
            .as_ref()
            .ok_or_else(|| "search service not configured".to_string())?;
        let actor = ibis_search::ActorContext::LOCAL;
        let results = service
            .ask_project(&actor, question)
            .await
            .map_err(|e| e.to_string())?;

        for (i, r) in results.iter().enumerate() {
            if r.id == expected_chunk_id {
                return Ok(1.0 / (i as f64 + 1.0));
            }
        }
        Ok(0.0)
    }

    /// `OptimizeLoop: for a defined number of random chunks, generate a
    /// question, evaluate retrieval, and reinforce valuable connections.
    pub async fn optimize_loop(&self, iterations: usize) -> Result<(), String> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| "database not connected".to_string())?;
        tracing::info!("Starting Optimization Loop for {iterations} iterations...");

        // 1. Select candidates (random).
        let ql = format!("SELECT id, content FROM file_chunk ORDER BY rand() LIMIT {iterations};");
        let outcome = db
            .execute(&ql)
            .await
            .map_err(|e| format!("failed to select chunks: {e}"))?;

        struct Chunk {
            id: String,
            content: String,
        }
        let mut chunks: Vec<Chunk> = Vec::new();
        for row in ibis_db::value::decode_row_list::<FileChunkRow>(
            outcome.first().unwrap_or(&Value::None),
            &ql,
        )
        .map_err(|e| format!("failed to parse chunks: {e}"))?
        {
            if let (Some(id), Some(content)) = (row.id, row.content) {
                let id = ibis_db::ids::coerce_record_id(&ibis_db::value::Value::from_t(id));
                if id.is_empty() || content.trim().is_empty() {
                    continue;
                }
                chunks.push(Chunk { id, content });
            }
        }

        for (i, c) in chunks.iter().enumerate() {
            tracing::debug!(
                "Optimization [{}/{}]: Processing chunk {}",
                i + 1,
                chunks.len(),
                c.id
            );

            // 2. Generate question.
            let question = match self.generate_synthetic_qa(&c.content).await {
                Ok(q) => q,
                Err(e) => {
                    tracing::warn!("Optimization: QA gen failed for {}: {e}", c.id);
                    continue;
                }
            };
            if question.trim().is_empty() {
                continue;
            }
            tracing::debug!("Optimization: Generated Question: {question}");

            // 3. Evaluate.
            let score = match self.evaluate_retrieval(&question, &c.id).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("Optimization: Eval failed: {e}");
                    continue;
                }
            };
            tracing::info!("Optimization: Chunk {} scored {score:.2}", c.id);

            // 4. Reinforce.
            if score > 0.0 {
                // WQ-9 T0.1: no write on the AST source row. The old block
                // updated `access_count`/`last_accessed` on a `file_chunk`
                // row that does not declare those fields (SCHEMAFULL rejects
                // the write). Dynamics reinforcement belongs to the
                // memory/reasoning buffer lane (WQ-9 T3.3).
                tracing::debug!(
                    "Optimization: chunk {} hit (score {score:.2}); reinforcement deferred to dynamics",
                    c.id
                );
            } else {
                tracing::warn!(
                    "Optimization: MISS. Question '{question}' did not retrieve {}.",
                    c.id
                );
            }
        }

        tracing::info!("Optimization Loop Complete.");
        Ok(())
    }
}

/// `SELECT id, content FROM file_chunk …` row (record ids decode from record
/// values and string shapes alike, Q3).
#[derive(Debug, Clone, SurrealValue)]
struct FileChunkRow {
    id: Option<String>,
    content: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D10 contract: the RAFT QA call-site declares the tier-S local route.
    #[test]
    fn raft_qa_route_hint_is_local_s() {
        assert_eq!(RAFT_QA_ROUTE_HINT, "local:S");
    }
}
