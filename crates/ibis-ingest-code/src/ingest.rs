//! Polyglot code ingest orchestration
//!
//!
//! Git tree as source of truth: `git ls-tree -r HEAD --name-only` (routed
//! through the credential-injecting runner, D-A07) lists active files, a
//! worker pool processes each one (hash-skip → HEAD marker refresh → chunk
//! persistence → symbol/call edges → log templates), and obsolete files are
//! pruned in 50-id batches. When the git command fails the scan falls back to
//! a directory walk (dot-dirs, configured ignores, unsupported extensions and
//! oversized files filtered out).
//!
//! Parity notes:
//! - **F-002 / F-A01 / F-A02**: every content-bearing value (paths, hashes,
//!   chunk content, symbol names, log formats/regexes) is bound via
//!   `smart_query` variables; only record identifiers and table names are
//!   interpolated, and pruned ids are validated with `is_safe_record_id`
//!   (F-A04).
//! - **F-A03**: chunk rows are created with `CREATE IF NOT EXISTS` and
//!   in-batch symbol nodes with `UPSERT` — a partial resume or a symbol id
//!   colliding with a previous file version no longer fails the whole batch
//!   transaction (the own comment claimed idempotency the SQL lacked).
//! - **F-A18**: `git ls-tree` goes through [`ibis_git::GitRunner`] ( used a
//!   raw `exec.Command`, bypassing credential masking).
//! - Cancellation: threaded `context.Context` through every stage; Rust
//!   relies on dropping the future (sg/git children are killed via
//!   `kill_on_drop`), following the wave-1 crate convention.
//! - Files are read once (hash + content from the same buffer) instead of
//!   the hash-then-seek-then-read two-pass; the discovery size filter
//!   (`max_file_size`, default 10 MiB) bounds every read.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ibis_db::executor::{Executor, Vars};
use ibis_db::schema::names as t;
use ibis_db::tables::{StructuralFingerprint, SymbolFingerprint};
use ibis_db::value::{RecordId, SurrealValue, I64};
use ibis_git::GitRunner;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use walkdir::WalkDir;

use crate::ast_chunker::{AstChunk, CallEdge, LogTemplate};
use crate::error::CodeIngestError;
use crate::ignore::{is_ignored, load_ignore_patterns};
use crate::install::ensure_ast_grep_rules;
use crate::rule_synth::{maybe_synthesize_for_sparse_ast, ContentGenerator};
use crate::sparse_ast::needs_rule_synthesis;

/// Coarse progress reporter for a long ingest call (`progress.Report —
/// the MCP-level throttle lives in the server lane).
pub type ProgressCallback = Arc<dyn Fn(u64, u64, &str) + Send + Sync>;

fn report(progress: Option<&ProgressCallback>, done: u64, total: u64, message: &str) {
    if let Some(p) = progress {
        p(done, total, message);
    }
}

/// The AI surface code ingest needs: embedding functionality
/// plus an optional rule-synthesis generator (`ContentGenerator` type
/// assertion on the same client).
#[async_trait]
pub trait CodeAIClient: Send + Sync {
    /// Sync embedding-half probe.
    fn is_embedding_functional(&self) -> bool;

    /// Rule-synthesis surface; `None` disables sparse-AST rescans
    /// (the `aiClient.(ContentGenerator)` assertion failing).
    fn as_content_generator(&self) -> Option<&dyn ContentGenerator> {
        None
    }
}

/// Adapter wiring [`ibis_ai::Client`] into [`CodeAIClient`] (the server lane
/// holds `Client`; passed the same struct for both halves).
pub struct AiClientAdapter(pub Arc<ibis_ai::Client>);

#[async_trait]
impl CodeAIClient for AiClientAdapter {
    fn is_embedding_functional(&self) -> bool {
        self.0.is_embedding_functional()
    }

    fn as_content_generator(&self) -> Option<&dyn ContentGenerator> {
        Some(self.0.as_ref())
    }
}

/// Fn-item helper: owned file name from a path (HRTB — N-A14).
fn os_file_name_string(path: &std::ffi::OsStr) -> String {
    path.to_string_lossy().into_owned()
}

/// Scans the repository and updates vector embeddings for any modified or new
/// files.
///
/// `cfg = None` keeps the original semantics: the supported-extension filter is
/// empty, so no file is chunked (only the prune phase still runs) — the
/// server lane always passes a config (F-A12 documents the trap).
pub async fn ingest_codebase(
    db: Arc<dyn Executor>,
    ai: Arc<dyn CodeAIClient>,
    repo_path: &str,
    repo_id: &str,
    repo_label: &str,
    cfg: Option<&ibis_core::config::Config>,
    progress: Option<ProgressCallback>,
) -> Result<(), CodeIngestError> {
    // WQ-13 B6: identity is assigned. The caller passes the resolved
    // `repo:<ulid>` (or an existing legacy `repo:<slug>` row id); a display
    // name is a label only and never becomes a record id.
    let Some(repo_id) = ibis_db::ids::canonical_repo_ref(repo_id) else {
        return Err(CodeIngestError::other(format!(
            "invalid repo id: {repo_id:?}"
        )));
    };
    let repo_id = repo_id.as_str();
    let repo_name = repo_label;
    // Scenario: filepath.Abs: clean absolute path (no symlink resolution).
    let abs_path: PathBuf = if Path::new(repo_path).is_absolute() {
        PathBuf::from(repo_path)
    } else {
        std::env::current_dir()?.join(repo_path)
    };

    tracing::info!("Starting code analysis for: {}", abs_path.display());
    report(progress.as_ref(), 0, 4, "Scanning repository");
    let _ = ensure_ast_grep_rules();

    if !ai.is_embedding_functional() {
        return Err(CodeIngestError::other(
            "AI vectorization is disabled: embedding provider not configured (set embedding.provider and embedding.model in config.json)",
        ));
    }

    // Load ignore patterns (load failures are non-fatal; empty file set → no
    // patterns).
    let ignore_patterns = load_ignore_patterns(&abs_path);

    // Prepare lookup maps from config.
    let supported_exts: HashSet<String> = cfg
        .map(|c| {
            c.supported_extensions
                .iter()
                .map(|e| e.to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let ignored_dirs: HashSet<String> = cfg
        .map(|c| c.ignored_dirs.iter().cloned().collect())
        .unwrap_or_default();
    let ignored_files: HashSet<String> = cfg
        .map(|c| c.ignored_files.iter().cloned().collect())
        .unwrap_or_default();
    let max_size: i64 = match cfg {
        Some(c) if c.max_file_size > 0 => c.max_file_size,
        _ => 10 * 1024 * 1024, // default 10MB
    };
    let num_workers: usize = match cfg {
        Some(c) if c.code_concurrency > 0 => c.code_concurrency.max(1) as usize,
        _ => 5, // safer default to avoid DB overload
    };

    // 3. Get active files via git (D-A07: through the injecting runner).
    let mut active_files: HashSet<String> = HashSet::new();
    let mut pending: Vec<(PathBuf, String)> = Vec::new();

    match GitRunner::anonymous()
        .run(
            abs_path.to_string_lossy().as_ref(),
            &["ls-tree", "-r", "HEAD", "--name-only"],
        )
        .await
    {
        Ok(out) => {
            for rel in String::from_utf8_lossy(&out).lines() {
                let rel = rel.trim();
                if rel.is_empty() {
                    continue;
                }
                let full_path = abs_path.join(rel);
                let Ok(meta) = std::fs::metadata(&full_path) else {
                    continue;
                };
                // Fn-item path (HRTB) — N-A14 (see ibis-ingest-git note).
                let name = full_path
                    .file_name()
                    .map(os_file_name_string)
                    .unwrap_or_default();
                if ignored_files.contains(&name)
                    || is_ignored(&full_path, &abs_path, &ignore_patterns, false)
                {
                    continue;
                }
                let ext = crate::ast_chunker::path_ext(&full_path.to_string_lossy()).to_lowercase();
                if !supported_exts.contains(&ext) {
                    continue;
                }
                if i64::try_from(meta.len()).unwrap_or(i64::MAX) > max_size {
                    tracing::debug!(
                        "Skipping large file: {} ({} bytes)",
                        full_path.display(),
                        meta.len()
                    );
                    continue;
                }
                active_files.insert(rel.to_string());
                pending.push((full_path, rel.to_string()));
            }
        }
        Err(git_err) => {
            // Fallback to directory walk.
            tracing::warn!(
                "git ls-tree failed for {} ({git_err}). Falling back to directory walk.",
                abs_path.display()
            );
            walk_active_files(
                &abs_path,
                &ignore_patterns,
                &supported_exts,
                &ignored_dirs,
                &ignored_files,
                max_size,
                &mut active_files,
                &mut pending,
            )?;
        }
    }

    report(progress.as_ref(), 2, 4, "Processing files");

    // Worker pool bounded by `code_concurrency` (default 5).
    let semaphore = Arc::new(Semaphore::new(num_workers));
    let mut tasks: JoinSet<Result<(), CodeIngestError>> = JoinSet::new();
    for (full_path, rel_path) in pending {
        let db = db.clone();
        let ai = ai.clone();
        let repo_id = repo_id.to_string();
        let repo_name = repo_name.to_string();
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| CodeIngestError::other(e.to_string()))?;
        tasks.spawn(async move {
            let _permit = permit;
            let res = process_file(
                db.as_ref(),
                ai.as_ref(),
                &full_path,
                &rel_path,
                &repo_id,
                &repo_name,
            )
            .await;
            if let Err(err) = &res {
                tracing::error!("Error processing {}: {err}", full_path.display());
            }
            res
        });
    }
    while let Some(joined) = tasks.join_next().await {
        // Per-file failures were already logged inside the task; a panicking
        // worker would surface here ( would crash the process).
        if let Err(e) = joined {
            tracing::error!("code ingest worker task failed: {e}");
        }
    }

    // Prune phase: delete files from DB that are no longer active in git HEAD.
    // F12/B4: prune failures propagate — a failed reconciliation must not
    // masquerade as a completed ingest.
    prune_repo(db.as_ref(), &abs_path, &active_files).await?;

    tracing::info!("Code analysis complete for {}", abs_path.display());
    report(progress.as_ref(), 4, 4, "Ingest complete");
    Ok(())
}

/// Directory-walk fallback (`filepath.Walk closure): skips dot-dirs,
/// configured ignored dirs/files, ignored paths, unsupported extensions and
/// oversized files. Walk errors abort the scan (parity).
#[allow(clippy::too_many_arguments)]
fn walk_active_files(
    abs_path: &Path,
    ignore_patterns: &[String],
    supported_exts: &HashSet<String>,
    ignored_dirs: &HashSet<String>,
    ignored_files: &HashSet<String>,
    max_size: i64,
    active_files: &mut HashSet<String>,
    pending: &mut Vec<(PathBuf, String)>,
) -> Result<(), CodeIngestError> {
    let mut iter = WalkDir::new(abs_path)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry) = iter.next() {
        let entry = entry.map_err(|e| CodeIngestError::Walk(e.to_string()))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_dir() {
            if name.starts_with('.') && name != "." {
                iter.skip_current_dir();
                continue;
            }
            if ignored_dirs.contains(&name) {
                iter.skip_current_dir();
                continue;
            }
            if is_ignored(path, abs_path, ignore_patterns, true) {
                iter.skip_current_dir();
                continue;
            }
            continue;
        }

        if ignored_files.contains(&name) {
            continue;
        }
        if is_ignored(path, abs_path, ignore_patterns, false) {
            continue;
        }
        let ext = crate::ast_chunker::path_ext(path.to_string_lossy().as_ref()).to_lowercase();
        if !supported_exts.contains(&ext) {
            continue;
        }
        let size = i64::try_from(
            entry
                .metadata()
                .map_err(|e| CodeIngestError::Walk(e.to_string()))?
                .len(),
        )
        .unwrap_or(i64::MAX);
        if size > max_size {
            continue;
        }
        let rel = path
            .strip_prefix(abs_path)
            .map_err(|e| CodeIngestError::other(e.to_string()))?
            .to_string_lossy()
            .into_owned();
        // Normalize slashes for git matching (git always uses forward slashes).
        active_files.insert(rel.replace('\\', "/"));
        pending.push((path.to_path_buf(), rel));
    }
    Ok(())
}

/// The `source_file` row projection used by pruning (`SELECT id, path`).
/// `id` is optional so malformed rows are skipped per-row likewise.
#[derive(Debug, SurrealValue)]
struct PruneFileRow {
    id: Option<RecordId>,
    path: Option<String>,
}

/// The `SELECT hash FROM <file id>` projection.
#[derive(Debug, SurrealValue)]
struct FileHashRow {
    hash: Option<String>,
}

/// The `SELECT id, hash, batch_status FROM file_chunk WHERE file = …`
/// projection that drives the per-chunk resume/invalidate decision (F08/F10).
#[derive(Debug, SurrealValue)]
struct ChunkStateRow {
    id: Option<RecordId>,
    hash: Option<String>,
    batch_status: Option<String>,
}

/// Builds a [`Vars`] map from `(key, SurrealValue)` pairs.
fn vars_of(pairs: impl IntoIterator<Item = (&'static str, ibis_db::value::Value)>) -> Vars {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// SurrealDB 4 / SurrealKV marks contended transactions as retryable ("The
/// query was not executed due to a failed transaction" / "Transaction write
/// conflict. This transaction can be retried"). Concurrent ingest lanes (or
/// concurrent ingest suites against one sidecar) hit this; every ingest
/// write is idempotent (deterministic ids, UPSERT/DELETE), so a bounded
/// retry is safe and keeps the lanes from failing each other.
fn is_txn_conflict(err: &ibis_db::DbError) -> bool {
    let msg = err.to_string().to_lowercase();
    msg.contains("failed transaction")
        || msg.contains("transaction write conflict")
        || msg.contains("can be retried")
}

const TXN_MAX_ATTEMPTS: usize = 6;

/// `smart_query` with the bounded transaction-conflict retry.
async fn smart_query_retry(
    db: &dyn Executor,
    sql: &str,
    vars: Vars,
) -> Result<ibis_db::executor::QueryOutcome, CodeIngestError> {
    let mut attempt = 1usize;
    loop {
        match db.smart_query(sql, vars.clone()).await {
            Ok(outcome) => return Ok(outcome),
            Err(e) if attempt < TXN_MAX_ATTEMPTS && is_txn_conflict(&e) => {
                tracing::warn!(
                    "transaction conflict on attempt {attempt}/{TXN_MAX_ATTEMPTS}; retrying: {e}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(25 * attempt as u64)).await;
                attempt += 1;
            }
            Err(e) => return Err(CodeIngestError::other(e.to_string())),
        }
    }
}

/// Deletes DB rows for files that are no longer active in git HEAD
/// Record ids are validated with `is_safe_record_id`
/// before interpolation (F-A04).
async fn prune_repo(
    db: &dyn Executor,
    repo_path: &Path,
    active_files: &HashSet<String>,
) -> Result<(), CodeIngestError> {
    tracing::info!("Pruning obsolete files for {}...", repo_path.display());

    let separator = std::path::MAIN_SEPARATOR.to_string();
    let root = format!("{}{}", repo_path.display(), separator);
    let sql = format!(
        "SELECT id, path FROM {} WHERE string::starts_with(path, $root);",
        t::SOURCE_FILE
    );
    let outcome = db
        .smart_query(&sql, vars_of([("root", root.into_value())]))
        .await
        .map_err(|e| CodeIngestError::other(format!("failed to fetch files for pruning: {e}")))?;

    let rows: Vec<PruneFileRow> = outcome.rows(&sql)?;

    let mut to_delete: Vec<String> = Vec::new();
    for row in rows {
        let (Some(id), Some(path)) = (row.id, row.path) else {
            continue; // malformed row, skipped likewise
        };
        if path.is_empty() {
            continue;
        }
        // Calculate the relative path to match the active-files keys.
        let Ok(rel_os) = Path::new(&path).strip_prefix(repo_path) else {
            tracing::warn!("Failed to get relative path for {path}");
            continue;
        };
        let rel = rel_os.to_string_lossy().into_owned();
        let rel_git = rel.replace('\\', "/");
        // If the file is not in active files, it's not in git HEAD (or walk).
        if !active_files.contains(&rel_git) && !active_files.contains(&rel) {
            tracing::debug!("Deleting {} (Not in git HEAD / Walk)", path);
            to_delete.push(ibis_db::ids::format_record(&id));
        }
    }

    if to_delete.is_empty() {
        return Ok(());
    }

    tracing::info!("Deleting {} obsolete files...", to_delete.len());

    // WQ-9 T0.1 (F8): orphan pruning runs in the SAME transaction as the
    // file removal. One transaction per bounded batch (≤50 files) keeps the
    // batch shape of the old cleanup while making each file's AST subtree —
    // symbols, call edges, contains edges, chunks and the file row —
    // disappear atomically: a failure leaves the batch retryable instead of
    // stranding unreachable orphans. Epistemic edges (related_to,
    // derived_from, has_reasoning) are outside this T0.1 scope and are not
    // touched here.
    //
    // The symbol set has two sources: `contains` out-edges of this file and
    // the `file` back-link every symbol writer sets. The second one is
    // required because call-edge symbols (`persist_call_edges`) are not
    // linked through `contains` (live probe, SurrealDB 4.0.0) and would
    // otherwise survive the prune as orphans. `last_seen_at` is NOT touched
    // here (pruning is not a sighting).
    const PRUNE_BATCH: usize = 50;
    for batch in to_delete.chunks(PRUNE_BATCH) {
        let unsafe_count = batch
            .iter()
            .filter(|id| !ibis_db::ids::is_safe_record_id(id))
            .count();
        if unsafe_count > 0 {
            tracing::warn!("Prune batch had {unsafe_count} unsafe record ids; they were skipped");
        }
        let safe: Vec<&str> = batch
            .iter()
            .filter(|id| ibis_db::ids::is_safe_record_id(id))
            .map(|id| id.as_str())
            .collect();
        if safe.is_empty() {
            continue;
        }
        let mut txn_sql = String::from("BEGIN TRANSACTION; ");
        for (i, file_id) in safe.iter().enumerate() {
            txn_sql.push_str(&format!(
                "LET $s{i} = SELECT VALUE out FROM {contains} WHERE in = {file_id}; \
                 LET $o{i} = SELECT VALUE id FROM {symbols} WHERE file = {file_id}; \
                 DELETE {calls} WHERE in IN $s{i} OR out IN $s{i} OR in IN $o{i} OR out IN $o{i}; \
                 DELETE $s{i}; \
                 DELETE $o{i}; \
                 DELETE {contains} WHERE in = {file_id}; \
                 DELETE {chunks} WHERE file IN [{file_id}]; \
                 DELETE [{file_id}]; ",
                contains = t::CONTAINS,
                symbols = t::SYMBOL,
                calls = t::CALLS,
                chunks = t::FILE_CHUNK,
            ));
        }
        txn_sql.push_str("COMMIT TRANSACTION;");
        smart_query_retry(db, &txn_sql, Vars::new())
            .await
            .map_err(|e| CodeIngestError::other(format!("prune transaction failed: {e}")))?;
    }

    Ok(())
}

/// Processes one file: hash-skip, HEAD-marker refresh, chunk persistence,
/// symbol/call edges and log templates.
async fn process_file(
    db: &dyn Executor,
    ai: &dyn CodeAIClient,
    abs_path: &Path,
    rel_path: &str,
    repo_id: &str,
    repo_name: &str,
) -> Result<(), CodeIngestError> {
    // Read once; hash and content share the buffer. The discovery size
    // filter (max_file_size) bounds this read.
    let file_bytes = std::fs::read(abs_path)?;

    // 1. Calculate hash.
    let hash = file_hash(&file_bytes);

    // WQ-7 + F02: the `source_file` id is the array `[repo, file_path]` —
    // the **raw** repo-relative path (forward slashes, lossless; the SDK
    // renders/escapes it). One row per (repo, path): git ingest and code
    // ingest unify on it, and a new file version refreshes the row in place
    // (the version lives in the `hash` field and in the chunk rows).
    // WQ-13 B6: the `source_file` id carries the assigned repo id verbatim;
    // the display label only feeds the readable symbol/log-template slugs.
    let repo_ref = repo_id;
    let safe_repo_name = ibis_db::ids::sanitize_id(repo_name);
    let rel_normalized = ibis_db::ids::normalize_rel_path(rel_path);
    let file_id = ibis_db::ids::source_file_id(repo_ref, &rel_normalized);
    let file_record = ibis_db::ids::source_file_record(repo_ref, &rel_normalized);

    // 2. Check if changed / check if the version already exists.
    let select_sql = format!("SELECT hash FROM {file_id};");
    let current_db_hash = match db.execute(&select_sql).await {
        Ok(outcome) => outcome
            .rows::<FileHashRow>(&select_sql)
            .unwrap_or_default()
            .into_iter()
            .next()
            .and_then(|r| r.hash)
            .unwrap_or_default(),
        Err(_) => String::new(),
    };

    // Optimization: if the current DB hash matches the disk hash, the last
    // pass completed fully (F10/B3: the file hash is persisted only AFTER
    // every chunk batch of that pass was queued), so nothing to do.
    if !current_db_hash.is_empty() && current_db_hash == hash {
        return Ok(());
    }

    if !current_db_hash.is_empty() {
        tracing::debug!(
            "Hash mismatch for {}: DB={}, Disk={}",
            rel_path,
            truncate_hash(&current_db_hash),
            truncate_hash(&hash)
        );
    } else {
        tracing::debug!("File {} not found in DB or missing hash", rel_path);
    }

    tracing::info!("Processing {}...", rel_path);

    // 5. Chunk & persist (the async batch manager embeds later).
    let mut logs: Vec<LogTemplate> = Vec::new();
    let mut calls: Vec<CallEdge> = Vec::new();
    let mut parse_ok = false;
    let mut ast_chunks: Vec<AstChunk> = Vec::new();
    if let Ok((chunks, parsed_logs, parsed_calls)) =
        crate::ast_chunker::parse_ast(rel_path, &file_bytes).await
    {
        ast_chunks = chunks;
        logs = parsed_logs;
        calls = parsed_calls;
        parse_ok = true;
    }

    if parse_ok && needs_rule_synthesis(rel_path, &ast_chunks, &calls, &file_bytes) {
        if let Some(generator) = ai.as_content_generator() {
            let rewritten = maybe_synthesize_for_sparse_ast(
                generator,
                rel_path,
                &file_bytes,
                &ast_chunks,
                &calls,
            )
            .await;
            if rewritten {
                match crate::ast_chunker::parse_ast(rel_path, &file_bytes).await {
                    Ok((chunks, parsed_logs, parsed_calls)) => {
                        ast_chunks = chunks;
                        logs = parsed_logs;
                        calls = parsed_calls;
                    }
                    Err(_) => parse_ok = false,
                }
            }
        }
    }

    let valid_chunks: Vec<AstChunk> = if parse_ok && !ast_chunks.is_empty() {
        tracing::debug!(
            "  - Extracted {} AST chunks, {} log templates, and {} calls",
            ast_chunks.len(),
            logs.len(),
            calls.len()
        );

        // Persist calls (semantic architecture): translate AST call edges
        // into graph relations (symbol -> calls -> symbol).
        persist_call_edges(db, rel_path, repo_name, &file_id, &calls).await;
        ast_chunks
    } else {
        // Whole-file fallback chunking (F01: real line spans — all-zero
        // spans collapsed every fallback chunk onto the same record key).
        let raw_chunks = chunk_content(&file_bytes, 1000)?;
        raw_chunks
            .into_iter()
            .map(|(start, end, content)| AstChunk {
                symbol_name: String::new(),
                kind: String::new(),
                content,
                start_line: start as u32,
                end_line: end as u32,
            })
            .collect()
    };

    // WQ-9 T2.1: the structural fingerprint of this file version. Fallback
    // chunks carry no symbols, so a file parsed without AST rules has no
    // anchor (`anchor_hash = NONE`) and is skipped by the cluster resolver.
    let fingerprint = structural_fingerprint(&valid_chunks, &calls);
    let anchor_hash = fingerprint.is_anchored().then(|| fingerprint.digest());
    tracing::debug!(
        "  - Structural fingerprint for {rel_path}: symbols={} imports={} calls={} anchor={}",
        fingerprint.symbols.len(),
        fingerprint.imports.len(),
        fingerprint.call_edges.len(),
        anchor_hash.as_deref().unwrap_or("none")
    );

    // NOTE: old chunks are NOT deleted — history is kept.

    // 5.1 Persist log templates.
    if !logs.is_empty() {
        let mut sql = String::from("BEGIN TRANSACTION; ");
        let mut log_vars: Vars = Vars::new();
        for (i, log_def) in logs.iter().enumerate() {
            // ID based on file and line.
            let log_id = ibis_db::ids::format_record_id(
                t::LOG_TEMPLATE,
                &format!(
                    "{}_{}_{}",
                    safe_repo_name,
                    ibis_db::ids::sanitize_id(rel_path),
                    log_def.source_line
                ),
            );
            // Content goes through bound variables (F-002); the Windows
            // backslash JSON-encode workaround is no longer needed.
            let src_path = log_def.source_file.replace('\\', "/");
            log_vars.insert(
                format!("fmt{i}"),
                log_def.format_string.clone().into_value(),
            );
            log_vars.insert(format!("rx{i}"), log_def.regex.clone().into_value());
            log_vars.insert(format!("src{i}"), src_path.into_value());
            log_vars.insert(
                format!("line{i}"),
                I64::new(i64::from(log_def.source_line)).into_value(),
            );
            sql.push_str(&format!(
                "UPSERT {log_id} SET format_string = $fmt{i}, regex = $rx{i}, source_file = $src{i}, source_line = $line{i}, origin = 'ast'; "
            ));

            // Relate file -> log template.
            let rel_id = ibis_db::ids::format_record_id(
                t::EMITS_LOG,
                &format!(
                    "{}_{}_{}",
                    safe_repo_name,
                    ibis_db::ids::sanitize_id(rel_path),
                    i
                ),
            );
            // Deterministic edge id: re-ingest must be idempotent — SurrealDB 3.x
            // re-RELATE of an existing edge id errors (`already exists`), and
            // RELATION records cannot be upserted directly, so the idiom is
            // DELETE + RELATE inside the same transaction (D17 R5).
            sql.push_str(&format!(
                "DELETE {rel_id}; RELATE {file_id}->{}->{log_id} SET id = {rel_id}; ",
                t::EMITS_LOG
            ));
        }
        sql.push_str("COMMIT;");
        if let Err(err) = db.smart_query(&sql, log_vars).await {
            tracing::warn!("Failed to persist log templates for {rel_path}: {err}");
        }
    }

    // Batching logic.
    //
    // F08/F10 (B2/B3): the chunk state of the file is read ONCE and drives a
    // per-chunk decision — a chunk whose stored hash already equals the new
    // file hash is a resume of the same version (its content is identical by
    // deterministic chunking, so any embedding it carries is still valid and
    // it is left untouched); every other chunk carries NEW content on an
    // existing key, so its previous embedding is invalidated before the row
    // goes back to `pending`.
    let state_sql = format!(
        "SELECT id, hash, batch_status FROM {} WHERE file = {file_id};",
        t::FILE_CHUNK
    );
    let mut existing: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    if let Ok(outcome) = db.execute(&state_sql).await {
        for row in outcome
            .rows::<ChunkStateRow>(&state_sql)
            .unwrap_or_default()
        {
            let Some(id) = row.id else { continue };
            existing.insert(
                ibis_db::ids::format_record(&id),
                (
                    row.hash.unwrap_or_default(),
                    row.batch_status.unwrap_or_default(),
                ),
            );
        }
    }

    let batch_size = 100;
    let mut queue_failed = false;
    'batches: for (start, batch) in valid_chunks.chunks(batch_size).enumerate() {
        let batch_start = start * batch_size;
        let mut valid_batch: Vec<(usize, &AstChunk)> = Vec::new();
        for (k, chunk) in batch.iter().enumerate() {
            if !chunk.content.trim().is_empty() {
                valid_batch.push((batch_start + k, chunk));
            }
        }
        if valid_batch.is_empty() {
            continue;
        }

        let mut sql = String::from("BEGIN TRANSACTION; ");
        let mut batch_vars: Vars = Vars::new();
        let mut writes = 0usize;
        for (k, (_original_index, chunk_obj)) in valid_batch.iter().enumerate() {
            let chunk_id = ibis_db::ids::file_chunk_id(&file_id, i64::from(chunk_obj.start_line));
            // Same version already on disk (resume of an interrupted pass):
            // keep the row — its embedding, pending state or completed
            // embedding all stay valid.
            if existing
                .get(&chunk_id)
                .is_some_and(|(stored_hash, _)| stored_hash == &hash)
            {
                continue;
            }
            writes += 1;
            batch_vars.insert(format!("file{k}"), file_record.clone().into_value());
            batch_vars.insert(format!("hash{k}"), hash.clone().into_value());
            batch_vars.insert(
                format!("content{k}"),
                chunk_obj.content.clone().into_value(),
            );
            batch_vars.insert(
                format!("sym{k}"),
                chunk_obj.symbol_name.clone().into_value(),
            );
            batch_vars.insert(format!("kind{k}"), chunk_obj.kind.clone().into_value());
            batch_vars.insert(
                format!("s{k}"),
                I64::new(i64::from(chunk_obj.start_line)).into_value(),
            );
            batch_vars.insert(
                format!("e{k}"),
                I64::new(i64::from(chunk_obj.end_line)).into_value(),
            );

            // F08: the SET list includes `embedding = NONE` — a reused chunk
            // key with new content must never keep the previous version's
            // vector. `batch_status = 'pending'` re-queues it for embedding.
            // WQ-9 T0.1: `indexed_at` is the temporal anchor of the
            // file_chunk channel (age_days decay in `ask_project`).
            sql.push_str(&format!(
                "UPSERT {chunk_id} SET file=$file{k}, hash=$hash{k}, content=$content{k}, symbol_name=$sym{k}, kind=$kind{k}, start_line=$s{k}, end_line=$e{k}, indexed_at = time::now(), embedding = NONE, batch_status='pending'; "
            ));

            // If the chunk represents a symbol (function/class), explicitly
            // create the symbol node.
            if !chunk_obj.kind.is_empty()
                && !chunk_obj.kind.contains("snippet")
                && !chunk_obj.symbol_name.is_empty()
            {
                let symbol_id = ibis_db::ids::format_record_id(
                    t::SYMBOL,
                    &format!(
                        "{}_{}_{}",
                        safe_repo_name,
                        ibis_db::ids::sanitize_id(rel_path),
                        ibis_db::ids::sanitize_id(&chunk_obj.symbol_name)
                    ),
                );
                // UPSERT (F-A03): a symbol id from a previous file version
                // must not fail the whole batch transaction. WQ-9 T0.1:
                // `kind` is declared on the table and `last_seen_at` records
                // the sighting for the future age-based orphan sweep; the
                // T0.1 prune itself is file-removal only.
                sql.push_str(&format!(
                    "UPSERT {symbol_id} SET name = $sym{k}, kind = $kind{k}, file = $file{k}, last_seen_at = time::now(); "
                ));
                sql.push_str(&format!("RELATE {file_id}->{}->{symbol_id}; ", t::CONTAINS));
            }
        }
        if writes == 0 {
            // Fully-resumed batch: nothing to write.
            continue;
        }
        sql.push_str("COMMIT;");

        if let Err(err) = smart_query_retry(db, &sql, batch_vars).await {
            tracing::error!("Failed to persist pending chunks for {rel_path}: {err}");
            queue_failed = true;
            break 'batches;
        }
        tracing::info!(
            "  - Queued {}/{} chunks for {}",
            batch_start + batch.len(),
            valid_chunks.len(),
            rel_path
        );
    }

    if queue_failed {
        // F10/B3: the file hash must only advance after every chunk batch of
        // the version was queued — a partial pass stays retryable.
        return Err(CodeIngestError::other(format!(
            "chunk persistence failed for {rel_path}; file version left retryable"
        )));
    }

    // F10/B3: the file node (pointer to the current version) is written only
    // now that every chunk batch was queued. One row per (repo, rel_path);
    // no older-version rows to demote (the legacy "clear is_head" sweep is
    // gone with the composite key).
    //
    // The stale-chunk cleanup shares the same transaction: with the hash
    // UPSERT and the DELETE in separate statements, a crash or failure in
    // between would advance the hash with stale chunks still on disk — the
    // next pass would then early-return on the matching hash and those stale
    // duplicates would be served forever. One transaction makes
    // "hash = coherent version" atomic.
    let finalize_sql = format!(
        "BEGIN TRANSACTION; \
         UPSERT {file_id} SET hash = $hash, path = $path, rel_path = $rel, repo_name = $repo, anchor_hash = $anchor_hash, is_head = true, updated_at = time::now(); \
         DELETE {} WHERE file = {file_id} AND hash != $hash; \
         COMMIT TRANSACTION;",
        t::FILE_CHUNK
    );
    smart_query_retry(
        db,
        &finalize_sql,
        vars_of([
            ("hash", hash.clone().into_value()),
            ("path", path_str(abs_path).into_value()),
            ("rel", rel_normalized.clone().into_value()),
            ("repo", repo_name.into_value()),
            (
                "anchor_hash",
                match anchor_hash.clone() {
                    Some(value) => value.into_value(),
                    None => ibis_db::value::Value::None,
                },
            ),
        ]),
    )
    .await
    .map_err(|e| CodeIngestError::other(format!("file version finalize failed: {e}")))?;

    Ok(())
}

/// Persists call edges from AST extraction into the symbol graph
/// (the per-call node/edge SQL inside `processFile`). Best-effort: failures
/// are logged, never fatal ( discarded them silently — F-A15).
async fn persist_call_edges(
    db: &dyn Executor,
    rel_path: &str,
    repo_name: &str,
    file_id: &str,
    calls: &[CallEdge],
) {
    let safe_repo_name = ibis_db::ids::sanitize_id(repo_name);
    for call in calls {
        // Format the IDs exactly as the chunk builder does.
        let caller_symbol_id = ibis_db::ids::format_record_id(
            t::SYMBOL,
            &format!(
                "{}_{}_{}",
                safe_repo_name,
                ibis_db::ids::sanitize_id(rel_path),
                ibis_db::ids::sanitize_id(&call.caller_name)
            ),
        );
        let callee_symbol_id = ibis_db::ids::format_record_id(
            t::SYMBOL,
            &format!(
                "{}_{}_{}",
                safe_repo_name,
                ibis_db::ids::sanitize_id(rel_path),
                ibis_db::ids::sanitize_id(&call.callee_name)
            ),
        );

        // Upsert the nodes in case the chunk logic hasn't created them yet;
        // record links are bound as RecordId (LB-08). WQ-9 T0.1: every symbol
        // UPSERT refreshes `last_seen_at` (orphan-pruning anchor).
        let sql = format!(
            "UPSERT {caller_symbol_id} SET name = $caller, file = {file_id}, last_seen_at = time::now(); UPSERT {callee_symbol_id} SET name = $callee, file = {file_id}, last_seen_at = time::now(); RELATE {caller_symbol_id}->{}->{callee_symbol_id} SET file = $rel, line = $line;",
            t::CALLS
        );
        let call_vars = vars_of([
            ("caller", call.caller_name.clone().into_value()),
            ("callee", call.callee_name.clone().into_value()),
            ("rel", rel_path.into_value()),
            ("line", I64::new(i64::from(call.start_line)).into_value()),
        ]);
        if let Err(err) = db.smart_query(&sql, call_vars).await {
            tracing::warn!("Failed to persist call edge for {rel_path}: {err}");
        }
    }
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 8-char safe prefix for log lines (F-A05: sliced `[:8]` and could panic
/// on malformed rows).
fn truncate_hash(hash: &str) -> &str {
    let cut = {
        let mut cut = 8.min(hash.len());
        while cut > 0 && !hash.is_char_boundary(cut) {
            cut -= 1;
        }
        cut
    };
    &hash[..cut]
}

fn file_hash(content: &[u8]) -> String {
    let digest = Sha256::digest(content);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Builds the WQ-9 T2.1 structural fingerprint from the AST artifacts already
/// extracted by `process_file`. The signature is the chunk's first line; the
/// body is the rest. `snippet` fallback chunks and empty names are ignored.
/// Imports stay empty until an imports rule lands (the field is part of the
/// stable digest contract, so adding them later is not a schema change).
pub fn structural_fingerprint(chunks: &[AstChunk], calls: &[CallEdge]) -> StructuralFingerprint {
    let mut symbols = Vec::new();
    for chunk in chunks {
        let name = chunk.symbol_name.trim();
        if name.is_empty() || chunk.kind.contains("snippet") || chunk.content.trim().is_empty() {
            continue;
        }
        let mut lines = chunk.content.lines();
        let signature = lines.next().unwrap_or("").trim();
        let body = lines.collect::<Vec<_>>().join("\n");
        symbols.push(SymbolFingerprint {
            kind: chunk.kind.clone(),
            name: name.to_string(),
            signature_hash: sha256_hex(signature.as_bytes()),
            body_hash: sha256_hex(body.as_bytes()),
            start_line: chunk.start_line,
        });
    }
    symbols.sort_by(|a, b| (&a.name, &a.kind, a.start_line).cmp(&(&b.name, &b.kind, b.start_line)));
    symbols.dedup();

    let mut call_edges: Vec<String> = calls
        .iter()
        .filter(|call| !call.callee_name.trim().is_empty())
        .map(|call| format!("{}->{}", call.caller_name.trim(), call.callee_name.trim()))
        .collect();
    call_edges.sort();
    call_edges.dedup();

    StructuralFingerprint {
        symbols,
        imports: Vec::new(),
        call_edges,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Very naive chunking by lines/size. Production should
/// use a tokenizer or smarter splitter. F-A11: the scanner had a 64KB line
/// cap that failed whole files on long lines (minified code); Rust line
/// iteration has no cap. Invalid UTF-8 is replaced like the JSON-marshal
/// write path did.
///
/// F01: every chunk carries its **real** `start_line`/`end_line` (1-based) —
/// the composite chunk key is `[file, start_line]`, so a constant
/// `start_line = 0` collapsed all fallback chunks of a file onto one
/// record. The numbering stays correct when empty chunks are dropped later
/// (each chunk carries its own line span).
fn chunk_content(
    content: &[u8],
    size: usize,
) -> Result<Vec<(usize, usize, String)>, CodeIngestError> {
    let text = String::from_utf8_lossy(content);
    let mut chunks: Vec<(usize, usize, String)> = Vec::new();
    let mut current = String::new();
    let mut current_start = 0usize;
    let mut current_end = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        // Flush only a non-empty current chunk (F-A11: pushed an empty
        // chunk for an oversized first line and its 64KB scanner cap failed
        // whole files; Rust keeps the oversized line as its own chunk).
        if current.len() + line.len() > size && !current.is_empty() {
            chunks.push((current_start, current_end, std::mem::take(&mut current)));
        }
        if current.is_empty() {
            current_start = line_no;
        }
        current.push_str(line);
        current.push('\n');
        current_end = line_no;
    }
    if !current.is_empty() {
        chunks.push((current_start, current_end, current));
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_hash_is_sha256_hex() {
        // Well-known SHA-256 vector.
        assert_eq!(
            file_hash(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(file_hash(b"").len(), 64);
    }

    /// WQ-9 T2.1: the AST artifacts become stable symbol/body hashes and call
    /// edges; snippet/empty chunks are skipped and the digest is order-stable.
    #[test]
    fn structural_fingerprint_hashes_signature_body_and_skips_snippets() {
        let chunks = vec![
            AstChunk {
                symbol_name: "run".to_string(),
                kind: "rust-chunk".to_string(),
                content: "fn run() {\n  x\n}".to_string(),
                start_line: 1,
                end_line: 3,
            },
            AstChunk {
                symbol_name: "Snippet".to_string(),
                kind: "snippet".to_string(),
                content: "let x = 1;".to_string(),
                start_line: 5,
                end_line: 5,
            },
            AstChunk {
                symbol_name: String::new(),
                kind: "rust-chunk".to_string(),
                content: "orphan".to_string(),
                start_line: 7,
                end_line: 7,
            },
        ];
        let calls = vec![
            CallEdge {
                caller_name: "run".to_string(),
                callee_name: "helper".to_string(),
                start_line: 2,
            },
            CallEdge {
                caller_name: "run".to_string(),
                callee_name: "helper".to_string(),
                start_line: 2,
            },
        ];
        let fingerprint = structural_fingerprint(&chunks, &calls);
        assert_eq!(fingerprint.symbols.len(), 1);
        assert_eq!(fingerprint.symbols[0].name, "run");
        assert_eq!(
            fingerprint.symbols[0].signature_hash,
            sha256_hex(b"fn run() {")
        );
        assert_eq!(fingerprint.symbols[0].body_hash, sha256_hex(b"  x\n}"));
        assert_eq!(fingerprint.call_edges, vec!["run->helper".to_string()]);
        assert!(fingerprint.is_anchored());
        assert_eq!(fingerprint.digest().len(), 64);

        let mut reordered = fingerprint.clone();
        reordered.call_edges.reverse();
        assert_eq!(
            fingerprint.digest(),
            reordered.digest(),
            "the digest is order-stable"
        );
    }

    #[test]
    fn truncate_hash_never_panics() {
        // Scenario: sliced [:8] and panicked on malformed (<8 byte) DB hashes (F-A05).
        assert_eq!(truncate_hash(""), "");
        assert_eq!(truncate_hash("ab"), "ab");
        assert_eq!(truncate_hash("abcdefghij"), "abcdefgh");
        // Char-boundary safe: 6 bytes < 8 → returned whole.
        assert_eq!(truncate_hash("héllo"), "héllo");
    }

    #[test]
    fn chunk_content_matrix() {
        // Scenario: TestChunkContent.
        let text = "line1\nline2\nline3\nline4\nline5";
        // Infinite size → 1 chunk spanning the whole file.
        let chunks = chunk_content(text.as_bytes(), 100).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], (1, 5, format!("{text}\n")));

        // Small size → 1 line per chunk, real line numbers (F01).
        let chunks = chunk_content(text.as_bytes(), 10).unwrap();
        assert_eq!(chunks.len(), 5, "chunks: {chunks:?}");
        assert_eq!(chunks[0], (1, 1, "line1\n".to_string()));
        assert_eq!(chunks[4], (5, 5, "line5\n".to_string()));
    }

    /// F01: fallback chunks carry distinct, monotonic start lines — the
    /// composite chunk key `[file, start_line]` must not collapse them.
    #[test]
    fn chunk_content_start_lines_are_unique() {
        let line = "This is a sample line of text to simulate code content.\n";
        let text = line.repeat(30);
        let chunks = chunk_content(text.as_bytes(), 100).unwrap();
        assert!(chunks.len() > 3, "chunks: {chunks:?}");
        let mut starts: Vec<usize> = chunks.iter().map(|(s, _, _)| *s).collect();
        let unique = starts.len();
        starts.sort_unstable();
        starts.dedup();
        assert_eq!(unique, starts.len(), "start lines must be unique");
        assert!(
            starts.windows(2).all(|w| w[0] < w[1]),
            "start lines must be monotonic: {starts:?}"
        );
        // Line spans are contiguous and cover the file.
        assert_eq!(chunks.first().unwrap().0, 1);
        assert_eq!(chunks.last().unwrap().1, 30);
        for w in chunks.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0, "spans must be contiguous: {chunks:?}");
        }
    }

    #[test]
    fn chunk_content_large_input_scenario() {
        // Benchmark scenario: 1000 lines, small chunk size
        // forces many splits — pin the behavior, not the perf.
        let line = "This is a sample line of text to simulate code content.\n";
        let text = line.repeat(1000);
        let chunks = chunk_content(text.as_bytes(), 100).unwrap();
        assert!(chunks.len() > 10);
        assert!(chunks.iter().all(|c| !c.2.trim().is_empty()));
    }

    #[test]
    fn chunk_content_long_line_is_not_dropped() {
        // F-A11: a single line larger than the chunk size must not fail the
        // file (the 64KB scanner cap errored out the whole ingest).
        let long_line = "x".repeat(70_000);
        let text = format!("{long_line}\nshort\n");
        let chunks = chunk_content(text.as_bytes(), 1000).unwrap();
        assert!(!chunks.is_empty());
        assert!(chunks[0].2.starts_with("xxxx"));
        assert!(chunks.iter().any(|c| c.2.contains("short")));
    }

    #[test]
    fn vars_of_builds_map() {
        let v = vars_of([("a", "x".into_value()), ("b", I64::new(3).into_value())]);
        assert_eq!(v.len(), 2);
    }

    // -----------------------------------------------------------------------
    // WQ-9 T0.1 — live AST timestamps + transactional orphan pruning
    // -----------------------------------------------------------------------

    /// Runs one `SELECT count() …` and returns the scalar (0 on empty).
    async fn count_rows(exec: &dyn Executor, sql: &str) -> i64 {
        #[derive(Debug, ibis_db::value::SurrealValue)]
        struct CountRow {
            count: Option<surrealdb::types::Number>,
        }
        let base = sql.trim().trim_end_matches(';');
        let sql = format!("{base} GROUP ALL;");
        let outcome = exec
            .smart_query(&sql, Vars::new())
            .await
            .unwrap_or_else(|e| panic!("count query failed ({sql}): {e}"));
        let rows: Vec<CountRow> = outcome
            .rows(&sql)
            .unwrap_or_else(|e| panic!("decode count ({sql}): {e}"));
        rows.first()
            .and_then(|r| r.count.clone())
            .and_then(|n| n.to_int())
            .unwrap_or(0)
    }

    /// WQ-9 T0.1 live: `process_file` stamps `symbol.kind`/`last_seen_at` and
    /// `file_chunk.indexed_at`; `prune_repo` then removes the dropped file's
    /// whole subtree (symbols, calls, contains, chunks, file row) in one
    /// transaction while the sibling file stays intact.
    #[tokio::test]
    async fn live_ast_timestamps_and_orphan_prune() {
        let url = std::env::var("IBIS_SPIKE_SURREAL_URL")
            .unwrap_or_else(|_| "ws://127.0.0.1:38000".to_string());
        let db_name = format!("ingest_unit_{}", uuid::Uuid::new_v4().simple());
        let exec = match ibis_db::executor::SurrealDbExecutor::connect(
            &url,
            "ibis_db_tests",
            &db_name,
            "root",
            "root",
        )
        .await
        {
            Ok(exec) => exec,
            Err(err) => {
                if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                    panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
                }
                eprintln!("live: SurrealDB not reachable ({err}), skipping");
                return;
            }
        };
        ibis_db::schema::init_schema(&exec)
            .await
            .expect("init schema");

        struct NoAi;
        #[async_trait::async_trait]
        impl CodeAIClient for NoAi {
            fn is_embedding_functional(&self) -> bool {
                false
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        std::fs::write(
            repo.join("a.go"),
            "package demo\n\nfunc Alpha() {\n\tBeta()\n}\n",
        )
        .unwrap();
        std::fs::write(repo.join("b.go"), "package demo\n\nfunc Beta() {}\n").unwrap();

        let repo_name = "wq9_unit_repo";
        let repo_ref = ibis_db::ids::format_record_id("repo", "wq9_unit_repo");
        for name in ["a.go", "b.go"] {
            process_file(&exec, &NoAi, &repo.join(name), name, &repo_ref, repo_name)
                .await
                .unwrap_or_else(|e| panic!("process_file({name}): {e}"));
        }

        let file_a = ibis_db::ids::source_file_id(&repo_ref, "a.go");
        let file_b = ibis_db::ids::source_file_id(&repo_ref, "b.go");

        // AST chunk symbols carry the rule kind and a sighting stamp.
        assert!(
            count_rows(
                &exec,
                &format!(
                    "SELECT count() FROM symbol WHERE file = {file_a} AND kind = 'go-chunk' AND name != NONE;"
                )
            )
            .await
                >= 1,
            "the function symbol must carry kind"
        );
        let symbols_a = count_rows(
            &exec,
            &format!("SELECT count() FROM symbol WHERE file = {file_a};"),
        )
        .await;
        assert!(symbols_a >= 1, "symbol rows for a.go");
        assert_eq!(
            count_rows(
                &exec,
                &format!(
                    "SELECT count() FROM symbol WHERE file = {file_a} AND last_seen_at != NONE;"
                )
            )
            .await,
            symbols_a,
            "every symbol UPSERT stamps last_seen_at"
        );

        let chunks_a = count_rows(
            &exec,
            &format!("SELECT count() FROM file_chunk WHERE file = {file_a};"),
        )
        .await;
        assert!(chunks_a >= 1, "chunk rows for a.go");
        assert_eq!(
            count_rows(
                &exec,
                &format!(
                    "SELECT count() FROM file_chunk WHERE file = {file_a} AND indexed_at != NONE;"
                )
            )
            .await,
            chunks_a,
            "every chunk UPSERT stamps indexed_at"
        );

        // Drop a.go: prune keeps only b.go as active.
        let active: HashSet<String> = ["b.go".to_string()].into_iter().collect();
        prune_repo(&exec, repo, &active).await.expect("prune_repo");

        assert_eq!(
            count_rows(
                &exec,
                &format!("SELECT count() FROM source_file WHERE id = {file_a};")
            )
            .await,
            0,
            "pruned file row is gone"
        );
        assert_eq!(
            count_rows(
                &exec,
                &format!("SELECT count() FROM symbol WHERE file = {file_a};")
            )
            .await,
            0,
            "orphan symbols are gone"
        );
        assert_eq!(
            count_rows(
                &exec,
                &format!("SELECT count() FROM contains WHERE in = {file_a};")
            )
            .await,
            0,
            "orphan contains edges are gone"
        );
        assert_eq!(
            count_rows(
                &exec,
                &format!("SELECT count() FROM file_chunk WHERE file = {file_a};")
            )
            .await,
            0,
            "orphan chunks are gone"
        );
        // No call edge may dangle on a deleted symbol.
        assert_eq!(
            count_rows(
                &exec,
                "SELECT count() FROM calls WHERE in NOT IN (SELECT VALUE id FROM symbol) OR out NOT IN (SELECT VALUE id FROM symbol);"
            )
            .await,
            0,
            "no call edge points at a deleted symbol"
        );
        // The sibling file survives untouched.
        assert_eq!(
            count_rows(
                &exec,
                &format!("SELECT count() FROM source_file WHERE id = {file_b};")
            )
            .await,
            1,
            "sibling file row survives"
        );
        assert!(
            count_rows(
                &exec,
                &format!("SELECT count() FROM file_chunk WHERE file = {file_b};")
            )
            .await
                >= 1,
            "sibling chunks survive"
        );
        assert!(
            count_rows(
                &exec,
                &format!("SELECT count() FROM symbol WHERE file = {file_b};")
            )
            .await
                >= 1,
            "sibling symbols survive"
        );

        let _ = exec
            .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
            .await;
    }
}
