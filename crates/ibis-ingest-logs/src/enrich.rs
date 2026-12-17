//! Enrichment: resolves file / symbol / baseline context for classified
//! anomalies using stack parsing + SurrealDB + code search.
//!
//! Stages per anomaly: baseline resolution (project record → workspace HEAD →
//! DB branch tip), stack-frame extraction, basename → repo-relative path
//! resolution, keyword/template/vector code-context search, and cause
//! synthesis (heuristic or AI-refined).
//!
//! Seams: the vector-search stage goes through [`CodeSearch`] (lane H provides
//! the `ibis-search` implementation); HEAD probes go through
//! [`ibis_git::GitRunner`] (D-A07). All SQL binds variables (F-002).

use std::sync::OnceLock;

use async_trait::async_trait;

use ibis_db::executor::{vars, Vars};
use ibis_db::ids::{format_record_id, sanitize_id};
use ibis_db::schema::names as schema;
use ibis_db::value::{SurrealValue, I64};

use crate::analyzer::{LogAnalyzer, SemanticError};

/// D10 per-task routing: the one-sentence root-cause refinement is a tier-S
/// local task (cloud fallback preserved by the `local:` base).
const ENRICH_ROUTE_HINT: &str = "local:S";

/// Temporal baseline used when correlating log frames to source
///
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TemporalBaseline {
    /// session | workspace_head | db_branch | project_record | log_version |
    /// nearest_ancestor | unknown
    pub source: String,
    pub commit: String,
    pub branch: String,
    pub repo: String,
    /// WQ-11 T2.3: the `version_ref` the log declared (tag/branch/version).
    pub version_ref: String,
    /// WQ-11 T2.3: the version acquisition's confidence (0.0 = none).
    pub confidence: f64,
    /// WQ-11 T2.3: the acquisition layer that produced the version.
    pub version_source: String,
    /// WQ-11 T2.3: a log-derived baseline must never overwrite
    /// `project.baseline_*` (spec §3.6).
    pub persist: bool,
}

impl TemporalBaseline {
    /// True when the baseline was derived from the log's own version metadata
    /// (as opposed to the project/workspace/DB fallback).
    pub fn is_log_derived(&self) -> bool {
        matches!(self.source.as_str(), "log_version" | "nearest_ancestor")
    }

    /// Full 40-hex commit OID when one is known.
    pub fn full_commit(&self) -> Option<&str> {
        let commit = self.commit.trim();
        (commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit())).then_some(commit)
    }
}

impl std::fmt::Display for TemporalBaseline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if !self.repo.is_empty() {
            parts.push(format!("repo={}", self.repo));
        }
        if !self.branch.is_empty() {
            parts.push(format!("branch={}", self.branch));
        }
        if !self.commit.is_empty() {
            let mut c = self.commit.clone();
            if c.chars().count() > 12 {
                c = c.chars().take(12).collect();
            }
            parts.push(format!("commit={c}"));
        }
        if !self.version_ref.is_empty() {
            parts.push(format!("version={}", self.version_ref));
        }
        if self.confidence > 0.0 {
            parts.push(format!("confidence={:.2}", self.confidence));
        }
        if !self.source.is_empty() {
            parts.push(format!("via={}", self.source));
        }
        if parts.is_empty() {
            return write!(f, "unknown");
        }
        write!(f, "{}", parts.join(" "))
    }
}

/// Scenario: panic / runtime frames: `at pkg.(*T).M ` or
///
fn re_go_paren_frame() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\(([^()\s]+\.[a-z0-9]+):(\d+)\)").expect("static regex")
    })
}

/// `at path/file.ext:12` frames.
fn re_go_at_frame() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(?:^|\s)(?:at\s+)?([\w./\\-]+\.[a-z0-9]+):(\d+)\b")
            .expect("static regex")
    })
}

/// Java frames: `at com.example.Service.run(Service.java:55)`
///
fn re_java_frame() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?i)at\s+([\w.$]+)\(([^()]+\.[a-z0-9]+):(\d+)\)").expect("static regex")
    })
}

/// Bare path tokens.
fn re_bare_path() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\b((?:[\w.-]+[\\/])+[\w.-]+\.[a-z0-9]{1,8})\b")
            .expect("static regex")
    })
}

/// Symbol hint for the paren-frame branch — hoisted to a static ( compiled
/// this regex inside the function on every call).
fn re_paren_symbol() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(?:\*\))?\.?([A-Za-z_][\w]*)\s+\(").expect("static regex")
    })
}

/// Pulls the most specific file/line/symbol from stack-like text
///
pub fn extract_stack_location(text: &str) -> (String, i64, String) {
    let text = text.trim();
    if text.is_empty() {
        return (String::new(), 0, String::new());
    }

    if let Some(m) = re_java_frame().captures(text) {
        let mut symbol = m.get(1).map(|c| c.as_str()).unwrap_or("").to_string();
        if let Some(idx) = symbol.rfind('.') {
            symbol = symbol[idx + 1..].to_string();
        }
        return (
            normalize_rel_path(m.get(2).map(|c| c.as_str()).unwrap_or("")),
            atoi_safe(m.get(3).map(|c| c.as_str()).unwrap_or("")),
            symbol,
        );
    }
    if let Some(m) = re_go_paren_frame().captures(text) {
        let sym = re_paren_symbol()
            .captures(text)
            .and_then(|sm| sm.get(1))
            .map(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        return (
            normalize_rel_path(m.get(1).map(|c| c.as_str()).unwrap_or("")),
            atoi_safe(m.get(2).map(|c| c.as_str()).unwrap_or("")),
            sym,
        );
    }
    if let Some(m) = re_go_at_frame().captures(text) {
        return (
            normalize_rel_path(m.get(1).map(|c| c.as_str()).unwrap_or("")),
            atoi_safe(m.get(2).map(|c| c.as_str()).unwrap_or("")),
            String::new(),
        );
    }
    if let Some(m) = re_bare_path().captures(text) {
        return (
            normalize_rel_path(m.get(1).map(|c| c.as_str()).unwrap_or("")),
            0,
            String::new(),
        );
    }
    (String::new(), 0, String::new())
}

/// Normalizes a source path to a forward-slash repo-relative form
///
pub fn normalize_rel_path(p: &str) -> String {
    let p = p.trim().replace('\\', "/");
    p.strip_prefix("./").unwrap_or(&p).to_string()
}

fn atoi_safe(s: &str) -> i64 {
    let mut n: i64 = 0;
    for r in s.chars() {
        if !r.is_ascii_digit() {
            break;
        }
        n = n * 10 + (r as i64 - '0' as i64);
    }
    n
}

/// Code-search seam for the vector stage (`search.Service.AskProject
/// projection — lane H implements with ibis-search; `None` in the analyzer
/// skips the stage).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodeSearchHit {
    pub path: String,
    pub content: String,
    pub is_current: bool,
}

#[async_trait]
pub trait CodeSearch: Send + Sync {
    async fn ask_project(&self, query: &str) -> crate::error::Result<Vec<CodeSearchHit>>;
}

/// DB row projection for the project record (baseline step 1).
#[derive(Debug, SurrealValue)]
pub(crate) struct BaselineRow {
    baseline_commit: Option<String>,
    baseline_branch: Option<String>,
    baseline_source: Option<String>,
}

/// DB row projection for the `file_at_commit` cache (WQ-11 T2.3).
#[derive(Debug, SurrealValue)]
pub(crate) struct FileAtCommitRow {
    content: Option<String>,
}

/// DB row projection for the repo branch-tip query (baseline step 3).
#[derive(Debug, SurrealValue)]
struct BranchTipRow {
    #[allow(dead_code)]
    name: Option<String>,
    branches: Option<Vec<String>>,
    tip_hashes: Option<Vec<String>>,
}

/// DB row projection for `source_file` basename resolution.
#[derive(Debug, SurrealValue)]
struct SourcePathRow {
    rel_path: Option<String>,
    path: Option<String>,
}

/// DB row projection for `SELECT count`.
#[derive(Debug, SurrealValue)]
struct CountRow {
    c: Option<I64>,
}

/// DB row projection for lexical file_chunk search.
#[derive(Debug, SurrealValue)]
struct ChunkSearchRow {
    rel_path: Option<String>,
    path: Option<String>,
    content: Option<String>,
}

/// DB row projection for log_template format search.
#[derive(Debug, SurrealValue)]
struct TemplateSearchRow {
    source_file: Option<String>,
    #[allow(dead_code)]
    source_line: Option<I64>,
    format_string: Option<String>,
}

impl LogAnalyzer {
    /// Fills File / Line / Symbol / Cause using stack parsing + SurrealDB /
    /// code search.
    pub(crate) async fn enrich_anomalies(
        &self,
        mut errors: Vec<SemanticError>,
    ) -> Vec<SemanticError> {
        if errors.is_empty() {
            return errors;
        }
        let baseline = resolve_baseline(self).await;
        let baseline_str = baseline.to_string();

        for e in errors.iter_mut() {
            e.baseline = baseline_str.clone();
            let mut source = "none";

            // 1) Stack / template text
            let loc_text = if e.stack_trace.is_empty() {
                &e.template
            } else {
                &e.stack_trace
            };
            let (f, line, sym) = extract_stack_location(loc_text);
            if !f.is_empty() {
                if e.file.is_empty() {
                    e.file = f;
                    source = "stack";
                }
                if e.line == 0 && line > 0 {
                    e.line = line;
                }
                if e.symbol.is_empty() && !sym.is_empty() {
                    e.symbol = sym;
                }
            }

            // 2) Resolve basename → repo-relative path (prefer current ingest)
            if !e.file.is_empty() && !e.file.contains('/') {
                let resolved = resolve_source_path(self, &e.file).await;
                if !resolved.is_empty() {
                    e.file = resolved;
                    source = if source == "stack" {
                        "stack+db"
                    } else {
                        "db_path"
                    };
                }
            }

            // 3) Keyword / hybrid search when file still missing or not in the graph
            let mut snippet = String::new();
            if e.file.is_empty() || !source_path_known(self, &e.file).await {
                let query = enrichment_query(e);
                let (path, snip, hit) =
                    search_code_context_at(self, query.as_str(), Some(&baseline), &e.file).await;
                if hit {
                    snippet = snip;
                    if !path.is_empty()
                        && (e.file.is_empty() || !source_path_known(self, &e.file).await)
                    {
                        e.file = path;
                        source = "search";
                    }
                }
            } else if e.cause.is_empty() {
                // Still try to fetch a snippet for cause synthesis
                let query = enrichment_query(e);
                let (_, snip, hit) =
                    search_code_context_at(self, query.as_str(), Some(&baseline), &e.file).await;
                if hit {
                    snippet = snip;
                }
            }

            // 4) Static log template already set SourceFile — ensure cause
            if !e.file.is_empty() && e.category.starts_with("Static Log:") && e.cause.is_empty() {
                e.cause = format!(
                    "Matched AST log template in {} (line {}) against emitted format string.",
                    e.file, e.line
                );
                if source == "none" {
                    source = "static_template";
                }
            }

            // 5) Cause from snippet / AI / heuristic
            if e.cause.is_empty() {
                e.cause = synthesize_cause(self, e, &snippet, &baseline).await;
            }
            let _ = source;
        }
        errors
    }
}

/// Builds the compact enrichment query text.
pub fn enrichment_query(e: &SemanticError) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !e.category.is_empty() {
        parts.push(e.category.clone());
    }
    let msg = if e.stack_trace.is_empty() {
        &e.template
    } else {
        &e.stack_trace
    };
    let msg = strip_log_noise(msg);
    if !msg.is_empty() {
        parts.push(msg);
    }
    let q = parts.join(" ");
    char_safe_truncate(&q, 400)
}

/// Drops leading slog-ish `key=value` prefixes commonly seen in this project's
/// logs.
pub fn strip_log_noise(s: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re_kv = RE.get_or_init(|| {
        regex::Regex::new(r#"(?i)^(?:time|level|msg)=("[^"]*"|[^\s]+)\s*"#).expect("static regex")
    });
    let mut s = s.trim().to_string();
    for _ in 0..6 {
        let ns = re_kv.replace_all(&s, "").into_owned();
        if ns == s {
            break;
        }
        s = ns.trim().to_string();
    }
    s.trim_matches(|c| c == '"' || c == '\'').to_string()
}

/// Resolves a bare basename to a repo-relative path from `source_file` rows
/// Bound variables (F-002).
async fn resolve_source_path(analyzer: &LogAnalyzer, basename: &str) -> String {
    let Some(db) = &analyzer.db else {
        return String::new();
    };
    if basename.is_empty() {
        return String::new();
    }
    let base = std::path::Path::new(&basename.replace('\\', "/"))
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let slash_base = format!("/{base}");
    let win_base = format!("\\{base}");
    let sql = format!(
        "SELECT rel_path, path FROM {}\n\t\tWHERE rel_path = $base\n\t\t   OR string::ends_with(rel_path, $slash_base)\n\t\t   OR string::ends_with(path, $slash_base)\n\t\t   OR string::ends_with(path, $win_base)\n\t\tORDER BY id\n\t\tLIMIT 8;",
        schema::SOURCE_FILE
    );
    let v: Vars = vars([
        ("base", base.as_str()),
        ("slash_base", slash_base.as_str()),
        ("win_base", win_base.as_str()),
    ]);
    let Ok(outcome) = db.smart_query(&sql, v).await else {
        return String::new();
    };
    let Ok(rows) = outcome.rows::<SourcePathRow>(&sql) else {
        return String::new();
    };
    let mut fallback = String::new();
    for row in rows {
        let rel = row
            .rel_path
            .filter(|r| !r.is_empty())
            .map(|r| normalize_rel_path(&r))
            .or_else(|| row.path.map(|p| normalize_rel_path(&p)))
            .unwrap_or_default();
        if rel.is_empty() {
            continue;
        }
        if fallback.is_empty() {
            fallback = rel.clone();
        }
        // Prefer paths that look like this repo (internal/..., cmd/...)
        if rel.starts_with("internal/") || rel.starts_with("cmd/") {
            return rel;
        }
    }
    fallback
}

/// Reports whether a normalized path exists in the `source_file` graph
/// Bound variables (F-002).
async fn source_path_known(analyzer: &LogAnalyzer, path: &str) -> bool {
    let Some(db) = &analyzer.db else {
        return false;
    };
    let path = path.trim();
    if path.is_empty() {
        return false;
    }
    let path = normalize_rel_path(path);
    let base = std::path::Path::new(&path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let slash_path = format!("/{path}");
    let sql = format!(
        "SELECT count() AS c FROM {}\n\t\tWHERE rel_path = $path\n\t\t   OR path = $path\n\t\t   OR string::ends_with(rel_path, $slash_path)\n\t\t   OR string::ends_with(rel_path, $base)\n\t\tGROUP ALL;",
        schema::SOURCE_FILE
    );
    let v: Vars = vars([
        ("path", path.as_str()),
        ("slash_path", slash_path.as_str()),
        ("base", base.as_str()),
    ]);
    let Ok(outcome) = db.smart_query(&sql, v).await else {
        return false;
    };
    let Ok(rows) = outcome.rows::<CountRow>(&sql) else {
        return false;
    };
    rows.first()
        .and_then(|r| r.c)
        .map(|c| c.get() > 0)
        .unwrap_or(false)
}

/// Lexical + template + vector code-context search.
/// Returns `(path, snippet, hit)`.
pub(crate) async fn search_code_context(
    analyzer: &LogAnalyzer,
    query: &str,
) -> (String, String, bool) {
    search_code_context_at(analyzer, query, None, "").await
}

/// WQ-11 T2.3: same search, but when the log carries a version the baseline
/// file bytes are read first (`file_at_commit` cache → `git show
/// <commit>:<path>`), so the snippet and line mapping are the ones the log
/// actually ran against instead of HEAD.
pub(crate) async fn search_code_context_at(
    analyzer: &LogAnalyzer,
    query: &str,
    baseline: Option<&TemporalBaseline>,
    path_hint: &str,
) -> (String, String, bool) {
    let query = query.trim();
    let Some(db) = &analyzer.db else {
        return (String::new(), String::new(), false);
    };
    if query.is_empty() {
        return (String::new(), String::new(), false);
    }

    // A) Version-aware as-of read: the exact file at the log's commit.
    if let Some(baseline) = baseline {
        if let Some(commit) = baseline.full_commit() {
            if !path_hint.trim().is_empty() {
                if let Some(content) = file_at_baseline(analyzer, commit, path_hint).await {
                    return (
                        normalize_rel_path(path_hint),
                        trim_snippet(&content, 280),
                        true,
                    );
                }
            }
        }
    }

    // A) Lexical search on file_chunk (works without embeddings)
    for term in distinctive_terms(query, 4) {
        if term.len() < 4 {
            continue;
        }
        let lowered = term.to_lowercase();
        let sql = format!(
            // WQ-7 lexical channel: BM25 on the file_chunk content index
            // replaces the lowercase-CONTAINS table scan.
            "SELECT file.rel_path as rel_path, file.path as path, content\n\t\t\tFROM {}\n\t\t\tWHERE content @1@ $term\n\t\t\tORDER BY search::score(1) DESC\n\t\t\tLIMIT 5;",
            schema::FILE_CHUNK
        );
        let Ok(outcome) = db
            .smart_query(&sql, vars([("term", lowered.as_str())]))
            .await
        else {
            continue;
        };
        let Ok(rows) = outcome.rows::<ChunkSearchRow>(&sql) else {
            continue;
        };
        for row in rows {
            let p = row
                .rel_path
                .filter(|r| !r.is_empty())
                .or(row.path.filter(|p| !p.is_empty()))
                .unwrap_or_default();
            let content = row.content.unwrap_or_default();
            if !p.is_empty() || !content.is_empty() {
                return (normalize_rel_path(&p), trim_snippet(&content, 280), true);
            }
        }
    }

    // B) Log templates by format_string / regex fragment
    for term in distinctive_terms(query, 4) {
        if term.len() < 4 {
            continue;
        }
        let sql = format!(
            "SELECT source_file, source_line, format_string\n\t\t\tFROM {}\n\t\t\tWHERE string::lowercase(format_string) CONTAINS string::lowercase($term)\n\t\t\tORDER BY id\n\t\t\tLIMIT 3;",
            schema::LOG_TEMPLATE
        );
        let Ok(outcome) = db.smart_query(&sql, vars([("term", term.as_str())])).await else {
            continue;
        };
        let Ok(rows) = outcome.rows::<TemplateSearchRow>(&sql) else {
            continue;
        };
        if let Some(row) = rows.first() {
            let p = row.source_file.clone().unwrap_or_default();
            if !p.is_empty() {
                let fs = row.format_string.clone().unwrap_or_default();
                return (normalize_rel_path(&p), trim_snippet(&fs, 200), true);
            }
        }
    }

    // C) Hybrid vector search when embeddings work (lane-H seam).
    if let (Some(svc), Some(ai)) = (&analyzer.code_search, &analyzer.ai) {
        if ai.is_functional() {
            if let Ok(results) = svc.ask_project(query).await {
                for r in &results {
                    if r.path.is_empty() && r.content.is_empty() {
                        continue;
                    }
                    // Prefer current HEAD chunks when correlating to baseline
                    if !r.is_current {
                        continue;
                    }
                    return (
                        normalize_rel_path(&r.path),
                        trim_snippet(&r.content, 280),
                        true,
                    );
                }
                for r in &results {
                    if !r.path.is_empty() || !r.content.is_empty() {
                        return (
                            normalize_rel_path(&r.path),
                            trim_snippet(&r.content, 280),
                            true,
                        );
                    }
                }
            }
        }
    }

    (String::new(), String::new(), false)
}

/// Builds a compact context block for the AI classification prompt
///
pub(crate) async fn gather_repo_hints(analyzer: &LogAnalyzer, lines: &[String]) -> String {
    if analyzer.db.is_none() || lines.is_empty() {
        return String::new();
    }
    let joined = lines.join("\n");
    let joined = char_safe_truncate(&joined, 600);
    let (path, snip, hit) = search_code_context(analyzer, &joined).await;
    if !hit {
        return String::new();
    }
    format!("Likely related source: {path}\nSnippet:\n{snip}")
}

/// Stop-word filtered keyword extraction.
pub fn distinctive_terms(query: &str, limit: usize) -> Vec<String> {
    let stop: [&str; 23] = [
        "error", "failed", "failure", "panic", "level", "time", "msg", "warn", "info", "debug",
        "the", "and", "for", "from", "with", "this", "that", "into", "unable", "cannot", "static",
        "log", "project",
    ];
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for f in query
        .to_lowercase()
        .split(|r: char| !(r.is_alphabetic() || r.is_numeric() || r == '_' || r == '-'))
    {
        if f.len() < 4 || stop.contains(&f) || seen.contains(f) {
            continue;
        }
        seen.insert(f.to_string());
        out.push(f.to_string());
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Truncates to at most `n` chars ( cut bytes; char-boundary safe in Rust —
/// the byte-slice version could split a UTF-8 rune).
pub(crate) fn trim_snippet(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let cut: String = s.chars().take(n).collect();
    format!("{cut}…")
}

fn char_safe_truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    s.chars().take(n).collect()
}

/// WQ-11 T2.3: resolves the log's own `version_ref` to a commit before the
/// project/workspace/DB fallback.
///
/// Order: a full/abbreviated commit in `resolved_commit` → the `version_ref`
/// resolved with `git rev-parse` (tag/branch; a moving branch is warned) → the
/// nearest ancestor by event time (`git rev-list -1 --before=…`) → `None`
/// (the caller falls back to the project baseline).
///
/// The result is **never** persisted onto `project.baseline_*`: the version
/// belongs to `log_source`/`log_file` (spec §3.6).
async fn resolve_version_baseline(analyzer: &LogAnalyzer) -> Option<TemporalBaseline> {
    let version = analyzer.version.as_ref()?;
    let version_ref = version.version_ref.clone().unwrap_or_default();
    let mut baseline = TemporalBaseline {
        repo: analyzer.project.clone(),
        source: "log_version".to_string(),
        branch: version.branch.clone().unwrap_or_default(),
        version_ref: version_ref.clone(),
        confidence: version.confidence,
        version_source: version.version_source.clone(),
        persist: false,
        ..Default::default()
    };

    let candidates = workspace_candidates(analyzer);
    // 1) A commit-like value (explicit/header) — resolve abbreviated OIDs.
    if let Some(commit) = version
        .resolved_commit
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Some(full) = resolve_commit_in(&analyzer.git, &candidates, commit).await {
            baseline.commit = full;
            return Some(baseline);
        }
        baseline.commit = commit.to_string();
        return Some(baseline);
    }

    if version_ref.is_empty() {
        return None;
    }

    // 2) Tag/branch → commit. A branch is moving: keep the resolution but warn.
    if is_safe_git_ref(&version_ref) {
        if let Some(full) = resolve_commit_in(&analyzer.git, &candidates, &version_ref).await {
            baseline.commit = full;
            if is_branch(&analyzer.git, &candidates, &version_ref).await {
                baseline.source = "log_version".to_string();
                tracing::warn!(
                    "[LOGS] version_ref `{version_ref}` is a moving branch; \
                     the resolved commit is a point-in-time baseline"
                );
            }
            return Some(baseline);
        }

        // 3) Nearest ancestor at the event time (file mtime as the anchor).
        if let Some(event_at) = event_time(analyzer) {
            if let Some(full) =
                nearest_ancestor(&analyzer.git, &candidates, &version_ref, event_at).await
            {
                baseline.commit = full;
                baseline.source = "nearest_ancestor".to_string();
                return Some(baseline);
            }
        }
    }

    // The version is known but not resolvable: keep it as a provisional
    // baseline so the report still carries provenance/confidence.
    Some(baseline)
}

/// Candidate working trees for git probes (live tree first).
fn workspace_candidates(analyzer: &LogAnalyzer) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(cfg) = &analyzer.cfg {
        candidates = ibis_core::workspace::candidate_paths(Some(cfg), &analyzer.project);
    }
    if candidates.is_empty() {
        if let Some(parent) = std::path::Path::new(&analyzer.path).parent() {
            candidates.push(parent.to_string_lossy().into_owned());
        }
    }
    candidates
}

/// Resolves any commit-ish to a full 40-hex OID in the first candidate repo.
async fn resolve_commit_in(
    git: &ibis_git::GitRunner,
    candidates: &[String],
    reference: &str,
) -> Option<String> {
    for dir in candidates {
        if !std::path::Path::new(dir).join(".git").exists() {
            continue;
        }
        let spec = format!("{reference}^{{commit}}");
        let Ok(out) = git
            .run(dir, &["rev-parse", "--verify", "--end-of-options", &spec])
            .await
        else {
            continue;
        };
        let oid = String::from_utf8_lossy(&out).trim().to_string();
        if oid.len() == 40 && oid.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(oid);
        }
    }
    None
}

/// True when `reference` names a local branch (moving).
async fn is_branch(git: &ibis_git::GitRunner, candidates: &[String], reference: &str) -> bool {
    for dir in candidates {
        if !std::path::Path::new(dir).join(".git").exists() {
            continue;
        }
        let spec = format!("refs/heads/{reference}");
        if let Ok(out) = git.run(dir, &["show-ref", "--verify", &spec]).await {
            if !String::from_utf8_lossy(&out).trim().is_empty() {
                return true;
            }
        }
    }
    false
}

/// `git rev-list -1 --before=<event time> <ref>`: the closest commit that
/// existed when the log event happened.
async fn nearest_ancestor(
    git: &ibis_git::GitRunner,
    candidates: &[String],
    reference: &str,
    event_at: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let before = event_at.to_rfc3339();
    for dir in candidates {
        if !std::path::Path::new(dir).join(".git").exists() {
            continue;
        }
        let Ok(out) = git
            .run(
                dir,
                &["rev-list", "-1", &format!("--before={before}"), reference],
            )
            .await
        else {
            continue;
        };
        let oid = String::from_utf8_lossy(&out).trim().to_string();
        if oid.len() == 40 && oid.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(oid);
        }
    }
    None
}

/// Event time anchor: the log file's modification time (the analyzer does not
/// parse per-line timestamps; the file mtime is the deterministic, conservative
/// bound for a rolling file).
fn event_time(analyzer: &LogAnalyzer) -> Option<chrono::DateTime<chrono::Utc>> {
    let modified = std::fs::metadata(&analyzer.path).ok()?.modified().ok()?;
    Some(chrono::DateTime::<chrono::Utc>::from(modified))
}

/// Rejects a log-supplied ref that could be parsed as a git option or that
/// carries shell/record-id hostiles. The value is always passed as one argv
/// element (no shell), so this is defense in depth.
fn is_safe_git_ref(reference: &str) -> bool {
    let reference = reference.trim();
    !reference.is_empty()
        && !reference.starts_with('-')
        && reference.len() <= 256
        && reference.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '@' | '+' | '-' | '~' | '^')
        })
        && !reference.contains("..")
}

/// WQ-11 T2.3: reads `path` at the baseline commit, preferring the
/// `file_at_commit` cache and falling back to `git show <commit>:<path>`.
async fn file_at_baseline(analyzer: &LogAnalyzer, commit: &str, path: &str) -> Option<String> {
    let path = normalize_rel_path(path);
    if path.is_empty() {
        return None;
    }
    if let Some(db) = &analyzer.db {
        let sql = format!(
            "SELECT content FROM {} WHERE oid = $oid AND path = $path LIMIT 1;",
            schema::FILE_AT_COMMIT
        );
        if let Ok(outcome) = db
            .smart_query(&sql, vars([("oid", commit), ("path", path.as_str())]))
            .await
        {
            if let Ok(rows) = outcome.rows::<FileAtCommitRow>(&sql) {
                if let Some(content) = rows
                    .into_iter()
                    .next()
                    .and_then(|row| row.content)
                    .filter(|content| !content.is_empty())
                {
                    return Some(content);
                }
            }
        }
    }
    let candidates = workspace_candidates(analyzer);
    for dir in candidates {
        if !std::path::Path::new(&dir).join(".git").exists() {
            continue;
        }
        let spec = format!("{commit}:{path}");
        if let Ok(out) = analyzer.git.run(&dir, &["show", &spec]).await {
            let content = String::from_utf8_lossy(&out).into_owned();
            if !content.is_empty() {
                return Some(content);
            }
        }
    }
    None
}

/// Resolves the code baseline for correlation:
/// 1) the log's own `version_ref` (WQ-11 T2.3) → 2) project record →
/// 3) workspace HEAD → 4) DB branch tip.
pub(crate) async fn resolve_baseline(analyzer: &LogAnalyzer) -> TemporalBaseline {
    if let Some(version_baseline) = resolve_version_baseline(analyzer).await {
        return version_baseline;
    }

    let mut b = TemporalBaseline {
        repo: analyzer.project.clone(),
        source: "unknown".to_string(),
        persist: true,
        ..Default::default()
    };

    // 1) Project record written by init_project / prior analysis
    if let (Some(db), true) = (&analyzer.db, !analyzer.project.is_empty()) {
        let project_id =
            format_record_id(schema::PROJECT, &sanitize_id(analyzer.identity_project()));
        let sql = format!(
            "SELECT baseline_commit, baseline_branch, baseline_source, name FROM {project_id};"
        );
        if let Ok(outcome) = db.execute(&sql).await {
            if let Ok(rows) = outcome.rows::<BaselineRow>(&sql) {
                if let Some(row) = rows.first() {
                    if let Some(c) = row.baseline_commit.as_ref().filter(|c| !c.is_empty()) {
                        b.commit = c.clone();
                        b.branch = row.baseline_branch.clone().unwrap_or_default();
                        b.source = row
                            .baseline_source
                            .clone()
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "project_record".to_string());
                        return b;
                    }
                    if let Some(br) = row.baseline_branch.as_ref().filter(|br| !br.is_empty()) {
                        b.branch = br.clone();
                        b.source = "project_record".to_string();
                    }
                }
            }
        }
    }

    // 2) Workspace HEAD (live tree first, then discovery_root clones)
    if let (Some(cfg), true) = (&analyzer.cfg, !analyzer.project.is_empty()) {
        let candidates = ibis_core::workspace::candidate_paths(Some(cfg), &analyzer.project);
        for dir in candidates {
            if !std::path::Path::new(&dir).join(".git").exists() {
                continue;
            }
            let (commit, branch) = git_head_and_branch(&analyzer.git, &dir).await;
            if !commit.is_empty() {
                b.commit = commit;
                b.branch = branch;
                b.source = "workspace_head".to_string();
                persist_baseline(analyzer, &b).await;
                return b;
            }
        }
    }

    // 3) DB branch tip for the assigned repo (WQ-13 B6: the repo id comes
    // from the caller's resolver; a lane without one skips this source
    // instead of deriving an id from the display name).
    if let (Some(db), Some(repo_id)) = (
        &analyzer.db,
        ibis_db::ids::canonical_repo_ref(&analyzer.repo_id),
    ) {
        let sql = format!(
            "SELECT name,\n\t\t\t\t->{contains}->{branch}.name as branches,\n\t\t\t\t->{contains}->{branch}->{pointed_to}->{commit}.hash as tip_hashes\n\t\t\tFROM {repo_id}\n\t\t\tORDER BY id LIMIT 1;",
            contains = schema::CONTAINS,
            branch = schema::BRANCH,
            pointed_to = schema::POINTED_TO,
            commit = schema::COMMIT,
        );
        if let Ok(outcome) = db.execute(&sql).await {
            if let Ok(rows) = outcome.rows::<BranchTipRow>(&sql) {
                if let Some(row) = rows.first() {
                    let hashes = row.tip_hashes.clone().unwrap_or_default();
                    let hashes: Vec<String> =
                        hashes.into_iter().filter(|h| !h.is_empty()).collect();
                    if let Some(first) = hashes.first() {
                        b.commit = first.clone();
                        b.source = "db_branch".to_string();
                        let branches: Vec<String> = row
                            .branches
                            .clone()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|x| !x.is_empty())
                            .collect();
                        if let Some(br) = branches.first() {
                            b.branch = br.clone();
                        }
                        persist_baseline(analyzer, &b).await;
                        return b;
                    }
                }
            }
        }
    }

    b
}

/// HEAD commit + abbreviated branch via the GitRunner (D-A07;
/// `gitHeadAndBranch` shelled out raw).
async fn git_head_and_branch(runner: &ibis_git::GitRunner, repo_dir: &str) -> (String, String) {
    let Ok(out) = runner.run(repo_dir, &["rev-parse", "HEAD"]).await else {
        return (String::new(), String::new());
    };
    let commit = String::from_utf8_lossy(&out).trim().to_string();
    let branch = match runner
        .run(repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
    {
        Ok(bout) => {
            let b = String::from_utf8_lossy(&bout).trim().to_string();
            if b == "HEAD" {
                String::new()
            } else {
                b
            }
        }
        Err(_) => String::new(),
    };
    (commit, branch)
}

/// Persists a resolved baseline back onto the project record
/// Bound variables (F-002).
async fn persist_baseline(analyzer: &LogAnalyzer, b: &TemporalBaseline) {
    // WQ-11 T2.3: a log-derived version is not the project baseline; it must
    // never overwrite `project.baseline_*` (spec §3.6).
    if !b.persist || b.is_log_derived() {
        return;
    }
    let Some(db) = &analyzer.db else {
        return;
    };
    if analyzer.project.is_empty() {
        return;
    }
    let project_id = format_record_id(schema::PROJECT, &sanitize_id(analyzer.identity_project()));
    let sql = format!(
        "UPSERT {project_id} SET baseline_commit = $commit, baseline_branch = $branch, baseline_source = $source;"
    );
    let _ = db
        .smart_query(
            &sql,
            vars([
                ("commit", b.commit.as_str()),
                ("branch", b.branch.as_str()),
                ("source", b.source.as_str()),
            ]),
        )
        .await;
}

/// Cause synthesis heuristic + AI refinement.
async fn synthesize_cause(
    analyzer: &LogAnalyzer,
    e: &SemanticError,
    snippet: &str,
    baseline: &TemporalBaseline,
) -> String {
    let ai_functional = analyzer
        .ai
        .as_ref()
        .map(|ai| ai.is_functional())
        .unwrap_or(false);

    if !snippet.is_empty() && !e.file.is_empty() {
        let mut base = format!("Correlated to {}", e.file);
        if e.line > 0 {
            base += &format!(":{}", e.line);
        }
        if !e.symbol.is_empty() {
            base += &format!(" ({})", e.symbol);
        }
        base += &format!(" using baseline {}. Nearby code: {}", baseline, snippet);
        if ai_functional {
            if let Some(refined) = refine_cause_with_ai(analyzer, e, snippet, baseline).await {
                return refined;
            }
        }
        return trim_snippet(&base, 500);
    }

    if !e.file.is_empty() {
        let mut msg = format!("Located at {}", e.file);
        if e.line > 0 {
            msg += &format!(":{}", e.line);
        }
        if !e.symbol.is_empty() {
            msg += &format!(" in {}", e.symbol);
        }
        msg += &format!(". Category: {}. Baseline: {}.", e.category, baseline);
        return msg;
    }

    if ai_functional {
        if let Some(refined) = refine_cause_with_ai(analyzer, e, snippet, baseline).await {
            return refined;
        }
    }

    if !e.category.is_empty() {
        return format!(
            "Classified as {:?}; no matching source location found in the knowledge graph for baseline {}.",
            e.category, baseline
        );
    }
    String::new()
}

/// One short AI-written root-cause sentence.
async fn refine_cause_with_ai(
    analyzer: &LogAnalyzer,
    e: &SemanticError,
    snippet: &str,
    baseline: &TemporalBaseline,
) -> Option<String> {
    let ai = analyzer.ai.as_ref()?;
    let prompt = format!(
        r#"You are diagnosing a production log anomaly for project {project} (code baseline: {baseline}).
Write ONE short root-cause sentence (max 40 words). Ground it in the code context when present. Do not invent APIs.
Category: {category}
File: {file}
Line: {line}
Symbol: {symbol}
Log/stack:
{stack}
Code context:
{snippet}
Reply with plain text only."#,
        project = analyzer.project,
        baseline = baseline,
        category = e.category,
        file = e.file,
        line = e.line,
        symbol = e.symbol,
        stack = trim_snippet(&e.stack_trace, 400),
        snippet = trim_snippet(snippet, 400),
    );

    let contents = [ibis_ai::types::Content {
        role: String::new(),
        parts: vec![ibis_ai::types::Part { text: prompt }],
    }];
    let cfg = ibis_ai::types::GenerationConfig {
        temperature: 0.1,
        route_hint: ENRICH_ROUTE_HINT.to_string(),
        ..Default::default()
    };
    let cand = ai.generate_content(&contents, cfg).await.ok()?;
    let out = cand.content.parts.first()?.text.clone();
    let out = out
        .trim()
        .trim_start_matches(['"', '\''])
        .trim_end_matches(['"', '\''])
        .to_string();
    Some(trim_snippet(&out, 400))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D10 contract: root-cause refinement declares tier S.
    #[test]
    fn enrich_route_hint_is_local_s() {
        assert_eq!(ENRICH_ROUTE_HINT, "local:S");
    }

    #[test]
    fn extract_stack_location_go_paren() {
        let text = "at github.com/example/checkout/internal/db.(*Client).Query (client.go:142)\nat github.com/example/checkout/internal/search.(*Engine).Ask (search.go:88)";
        let (file, line, _) = extract_stack_location(text);
        assert_eq!(file, "client.go", "file={file:?} want client.go");
        assert_eq!(line, 142, "line={line} want 142");
    }

    #[test]
    fn extract_stack_location_java() {
        let text = "java.lang.NullPointerException\n\tat com.example.Service.run(Service.java:55)";
        let (file, line, sym) = extract_stack_location(text);
        assert!(
            file == "Service.java" && line == 55,
            "got {file}:{line} want Service.java:55"
        );
        assert_eq!(sym, "run", "symbol={sym:?} want run");
    }

    #[test]
    fn distinctive_terms_skips_noise() {
        let terms = distinctive_terms("ERROR failed connection refused database host", 4);
        for t in &terms {
            assert!(
                t != "error" && t != "failed",
                "unexpected stop word {t:?} in {terms:?}"
            );
        }
        assert!(!terms.is_empty());
        assert!(
            terms
                .iter()
                .any(|t| t == "connection" || t == "refused" || t == "database"),
            "terms={terms:?} missing expected keywords"
        );
    }

    #[test]
    fn enrichment_query_uses_category() {
        let q = enrichment_query(&SemanticError {
            category: "DB timeout".into(),
            stack_trace: "time=1 level=ERROR msg=\"boom\"".into(),
            ..Default::default()
        });
        assert!(!q.is_empty());
    }

    #[test]
    fn trim_snippet_respects_char_boundaries() {
        // 4-byte emoji: byte-based truncation would split it.
        let s = "🦀".repeat(10);
        let out = trim_snippet(&s, 3);
        assert!(out.ends_with('…'));
        assert_eq!(out.trim_end_matches('…'), "🦀🦀🦀");
    }

    #[test]
    fn baseline_display_matches_reference_format() {
        let b = TemporalBaseline {
            source: "workspace_head".into(),
            commit: "0123456789abcdef".into(),
            branch: "main".into(),
            repo: "ibis".into(),
            ..Default::default()
        };
        assert_eq!(
            b.to_string(),
            "repo=ibis branch=main commit=0123456789ab via=workspace_head"
        );
        assert_eq!(TemporalBaseline::default().to_string(), "unknown");
    }

    /// WQ-11 T2.3: the log's own commit wins over HEAD and the as-of read
    /// returns the bytes of that commit, not the working tree.
    #[tokio::test]
    async fn version_baseline_reads_the_log_commit_not_head() {
        use std::process::Command;

        struct FakeDb;
        #[async_trait::async_trait]
        impl ibis_db::executor::Executor for FakeDb {
            async fn execute(
                &self,
                _sql: &str,
            ) -> Result<ibis_db::executor::QueryOutcome, ibis_db::DbError> {
                Err(ibis_db::DbError::NotInitialized)
            }
            async fn smart_query(
                &self,
                _sql: &str,
                _vars: ibis_db::executor::Vars,
            ) -> Result<ibis_db::executor::QueryOutcome, ibis_db::DbError> {
                Err(ibis_db::DbError::NotInitialized)
            }
        }

        let root = tempfile::tempdir().expect("tempdir");
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).expect("repo dir");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(repo.join("src/app.rs"), "fn main() { old(); }\n").expect("old file");
        git(&["add", "."]);
        git(&["commit", "-qm", "old"]);
        let old = git(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("src/app.rs"), "fn main() { new(); }\n").expect("new file");
        git(&["add", "."]);
        git(&["commit", "-qm", "new"]);

        let logs = root.path().join("logs/proj");
        std::fs::create_dir_all(&logs).expect("logs dir");
        let log_path = logs.join("app.log");
        std::fs::write(
            &log_path,
            format!("2026-11-18T00:00:00Z INFO boot commit={old}\n"),
        )
        .expect("log");

        let mut cfg = ibis_core::config::Config {
            logs_root: root.path().join("logs").to_string_lossy().into_owned(),
            projects: vec![ibis_core::config::ProjectConfig {
                name: "proj".into(),
                key: "proj".into(),
                working_repo_path: repo.to_string_lossy().into_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };
        cfg.log_ingestion.version_aware.enabled = true;

        let analyzer = LogAnalyzer::new_with_project_version(
            log_path.to_string_lossy().as_ref(),
            "proj",
            "",
            Some(std::sync::Arc::new(cfg)),
            Some(std::sync::Arc::new(FakeDb)),
            None,
        )
        .await;
        let baseline = resolve_baseline(&analyzer).await;
        assert_eq!(baseline.source, "log_version", "{baseline}");
        assert_eq!(baseline.commit, old, "{baseline}");
        assert!(
            !baseline.persist,
            "a log baseline never overwrites the project"
        );
        assert!(!baseline.is_log_derived() || baseline.version_source == "log_header");

        let (path, snippet, hit) =
            search_code_context_at(&analyzer, "old", Some(&baseline), "src/app.rs").await;
        assert!(hit, "the as-of read must find src/app.rs");
        assert_eq!(path, "src/app.rs");
        assert!(snippet.contains("old()"), "snippet={snippet:?}");
        assert!(
            !snippet.contains("new()"),
            "HEAD bytes leaked into the log baseline: {snippet:?}"
        );
        let head = std::fs::read_to_string(repo.join("src/app.rs")).expect("head");
        assert!(head.contains("new()"));
    }
}
