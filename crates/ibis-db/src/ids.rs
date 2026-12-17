//! Record-ID utilities.
//!
//! Semantics:
//! - [`format_record_id`] — angle-bracket wrapping for SurrealDB 3.0 compat,
//!   skipping re-wrap, with the numeric-ID exception on the `issue` table (Q4/Q5).
//! - [`source_file_id`] / [`file_chunk_id`] — canonical **array record ids**
//!   for the composite keys (WQ-7, SurrealDB 4 named id parts). The path
//!   component is the **raw repo-relative path** (F02: lossless — case,
//!   spaces, Unicode and special characters survive; collisions like
//!   `src/a-b.rs` vs `src/a/b.rs` or `Foo.rs` vs `foo.rs` are impossible),
//!   normalized to forward slashes. Ids are built as driver [`RecordId`]
//!   values and rendered with the SDK `to_sql` escaping (`'…'`/`"…"`
//!   literals, `\n`/`\t`/`\\`/quote escapes) — never hand-concatenated.
//! - [`is_safe_record_id`] — single record reference safe to interpolate,
//!   including the canonical array-id forms produced above (escape-aware
//!   structural validation) and their decoded renderings.
//! - [`sanitize_id`] — safe record-ID suffix (repo keys, symbol keys, …).
//! - [`escape_sql`] — legacy string-literal escaping (F-002: only for
//!   identifiers/internal use; all content-bearing queries must use bound
//!   variables via [`crate::executor::Executor::smart_query`]).
//! - [`coerce_record_id`] — accepts every legacy record-ID shape (Q3).

use surrealdb::types::{Array, RecordId, RecordIdKey, ToSql, Value};

use crate::schema::names::{REPO, SCOPE, SESSION};

/// Characters that make a record ID unsafe to interpolate.
const UNSAFE_ID_CHARS: [char; 8] = [';', '\n', '\r', '\t', ' ', '\'', '"', '\\'];

/// Maximum nesting depth accepted by the array-id validator.
const MAX_ARRAY_ID_DEPTH: usize = 3;

/// Reports whether `id` is a single Surreal record reference safe to interpolate.
pub fn is_safe_record_id(id: &str) -> bool {
    is_safe_record_id_depth(id, 0)
}

fn is_safe_record_id_depth(id: &str, depth: usize) -> bool {
    if depth > MAX_ARRAY_ID_DEPTH {
        return false;
    }
    let id = id.trim();
    if id.is_empty() {
        return false;
    }
    let Some((table, key)) = id.split_once(':') else {
        return false;
    };
    if table.is_empty() || key.is_empty() {
        return false;
    }
    if !safe_record_id_table().is_match(table) {
        return false;
    }
    let key = key.trim();
    // Array record id (WQ-7 composite keys): components carry their own
    // quoting/escaping rules, validated structurally (escape-aware — F02).
    if key.starts_with('[') && key.ends_with(']') {
        return is_safe_array_key(key, depth + 1);
    }
    if key
        .chars()
        .any(|c| matches!(c, ';' | '\n' | '\r' | '\t' | '\\'))
    {
        return false;
    }
    if key.chars().any(|c| UNSAFE_ID_CHARS.contains(&c)) {
        return false;
    }
    safe_record_id_key().is_match(key)
}

/// Validates the inside of a canonical array record id
/// (`[repo:⟨r⟩, 'src/a-b.rs', 42]`).
///
/// The split is **escape-aware**: quoted string components may contain any
/// character (the SDK `to_sql` rendering escapes quotes and backslashes and
/// escapes control characters as `\n`/`\t`), so only the literal structure is
/// policed — an unescaped quote, a trailing dangling escape or a raw newline
/// inside a literal is rejected.
fn is_safe_array_key(key: &str, depth: usize) -> bool {
    let inner = &key[1..key.len() - 1];
    if inner.trim().is_empty() {
        return false;
    }
    let mut parts: Vec<&str> = Vec::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut bracket = 0usize;
    let mut start = 0usize;
    for (i, c) in inner.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '[' => bracket += 1,
            ']' => {
                if bracket == 0 {
                    return false;
                }
                bracket -= 1;
            }
            ',' if bracket == 0 => {
                parts.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() || escaped || bracket != 0 {
        return false;
    }
    parts.push(&inner[start..]);
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            return false;
        }
        let bytes = part.as_bytes();
        if bytes.len() >= 2 && (bytes[0] == b'\'' || bytes[0] == b'"') {
            let q = bytes[0] as char;
            // Quoted string component: literal must close with the same
            // quote and its body must be escape-safe.
            if !part.ends_with(q) {
                return false;
            }
            if !is_safe_quoted_body(&part[1..part.len() - 1], q) {
                return false;
            }
        } else if part.bytes().all(|b| b.is_ascii_digit()) {
            // Integer component.
        } else if !is_safe_record_id_depth(part, depth) {
            return false;
        }
    }
    true
}

/// Validates the body of a quoted SurrealQL string literal: every backslash
/// escapes the following character, the matching quote never appears
/// unescaped, and no raw line break is carried inside the literal.
fn is_safe_quoted_body(body: &str, quote: char) -> bool {
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if chars.next().is_none() {
                return false;
            }
        } else if c == quote || matches!(c, '\n' | '\r') {
            return false;
        }
    }
    true
}

/// Splits a comma-separated record-id list **without breaking composite array
/// ids**: `source_file:[repo:acme, 'src/a,b.py'], commit:abc` yields two
/// entries. Commas inside `[...]` or inside quoted key components are data,
/// not separators.
///
/// The MCP tools document `source_refs` as a comma-separated string; a plain
/// `str::split(',')` shreds every array id (the default key form for
/// `source_file`/`file_chunk`), so the anchor and `derived_from` resolution
/// silently see malformed ids and skip them.
pub fn split_record_id_list(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut bracket = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in input.chars() {
        if let Some(q) = quote {
            current.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                current.push(c);
            }
            '[' | '{' | '(' => {
                bracket += 1;
                current.push(c);
            }
            ']' | '}' | ')' => {
                bracket = bracket.saturating_sub(1);
                current.push(c);
            }
            ',' if bracket == 0 => {
                let item = current.trim();
                if !item.is_empty() {
                    out.push(item.to_string());
                }
                current.clear();
            }
            _ => current.push(c),
        }
    }
    let item = current.trim();
    if !item.is_empty() {
        out.push(item.to_string());
    }
    out
}

/// Normalizes a repo-relative path for the composite id: forward slashes,
/// verbatim otherwise (F02 — case, spaces, Unicode and special characters
/// survive; Windows backslashes are separators, never filename characters).
pub fn normalize_rel_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Resolves the repo record key carried by a `repo_ref` (`repo:⟨name⟩`,
/// `` repo:`name` ``, `repo:name` or a bare repo name — sanitized like every
/// repo record key).
fn repo_key_from_ref(repo_ref: &str) -> String {
    let r = repo_ref.trim();
    if let Some((table, key)) = r.split_once(':') {
        if table.trim() == REPO {
            let key = key.trim();
            for (open, close) in [('⟨', '⟩'), ('`', '`')] {
                if key.starts_with(open) && key.ends_with(close) && key.len() >= 2 {
                    return key[open.len_utf8()..key.len() - close.len_utf8()].to_string();
                }
            }
            return key.to_string();
        }
    }
    sanitize_id(r)
}

/// Canonical [`RecordId`] for a `source_file` row: `[repo, file_path]`.
///
/// The path component is the **raw repo-relative path** (`normalize_rel_path`),
/// lossless per F02; the repo component keeps the sanitized repo-record key
/// convention. Git ingest and code ingest both build this record, so their
/// rows unify. Bind it as a variable (F-002) or render it with
/// [`source_file_id`] for interpolation.
pub fn source_file_record(repo_ref: &str, path: &str) -> RecordId {
    let repo = RecordId::new(REPO, repo_key_from_ref(repo_ref));
    RecordId::new(
        crate::schema::names::SOURCE_FILE,
        RecordIdKey::Array(Array::from(vec![
            Value::RecordId(repo),
            Value::String(normalize_rel_path(path)),
        ])),
    )
}

/// Canonical array record id for a `source_file` row, rendered by the SDK
/// (`to_sql` escaping — safe to interpolate after [`is_safe_record_id`]).
pub fn source_file_id(repo_ref: &str, path: &str) -> String {
    Value::RecordId(source_file_record(repo_ref, path)).to_sql()
}

/// Canonical [`RecordId`] for a `file_chunk` row: `[file_id, line]`.
///
/// `file` must be the [`source_file_record`] of the owning file; `line` is
/// the chunk's `start_line`.
pub fn file_chunk_record(file: &RecordId, line: i64) -> RecordId {
    RecordId::new(
        crate::schema::names::FILE_CHUNK,
        RecordIdKey::Array(Array::from(vec![
            Value::RecordId(file.clone()),
            Value::Number(surrealdb::types::Number::Int(line)),
        ])),
    )
}

/// Canonical array record id for a `file_chunk` row: `[file_id, line]`.
///
/// `file_ref` must be the canonical [`source_file_id`] rendering (its
/// components are already SDK-escaped and validated); `line` is the chunk's
/// `start_line`. The nested record component is concatenated, never
/// re-quoted.
pub fn file_chunk_id(file_ref: &str, line: i64) -> String {
    format!("file_chunk:[{}, {}]", file_ref.trim(), line)
}

/// Returns a SurrealDB record ID formatted with angled brackets for v3.0 compatibility.
///
/// If `id` already contains `:` it is treated as a complete record ID and only the
/// ID part is (re-)wrapped; already-wrapped IDs are returned unchanged. Numeric IDs
/// on the `issue` table stay unwrapped (Q5).
pub fn format_record_id(table: &str, id: &str) -> String {
    // Already-wrapped key (`⟨abc⟩`, e.g. decoded from a wrapped string
    // record id): return as-is — re-wrapping would produce `⟨⟨abc⟩⟩`.
    if id.starts_with('⟨') && id.ends_with('⟩') {
        return format!("{table}:{id}");
    }
    if id.contains(':') {
        // It's already a complete record ID; parse it and wrap only the ID part.
        if let Some((table_part, id_part)) = id.split_once(':') {
            // Don't re-wrap if already wrapped
            if id_part.starts_with('⟨') && id_part.ends_with('⟩') {
                return id.to_string();
            }
            if is_numeric_id(id_part) && table_part == "issue" {
                return format!("{table_part}:{id_part}");
            }
            return format!("{table_part}:⟨{id_part}⟩");
        }
        return id.to_string();
    }
    if is_numeric_id(id) && table == "issue" {
        return format!("{table}:{id}");
    }
    format!("{table}:⟨{id}⟩")
}

/// Formats a decoded [`RecordId`] into the project-canonical interpolated form
/// (angle-bracket wrap + numeric exception; array keys render through `to_sql`,
/// which yields the canonical `[component, …]` literal).
pub fn format_record(record: &RecordId) -> String {
    match &record.key {
        RecordIdKey::Number(n) => format!("{}:{n}", record.table),
        RecordIdKey::Array(arr) => format!("{}:{}", record.table, arr.to_sql()),
        RecordIdKey::String(s) => format_record_id(record.table.as_str(), s),
        other => format_record_id(record.table.as_str(), &other.to_sql()),
    }
}

/// Makes a string safe for use as a SurrealDB record ID suffix.
///
/// Lowercases, removes quotes completely, replaces every other character outside
/// `[a-z0-9_]` with underscores, collapses runs, and trims leading/trailing underscores.
pub fn sanitize_id(s: &str) -> String {
    // 1. Convert to lowercase
    let s = s.to_lowercase();
    // 2. Remove quotes completely (heuristic: they are often inside words)
    let s: String = s
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '`'))
        .collect();
    // 3. Replace all other invalid characters with underscore (/, \, ., -, :, {, }, =, >, space, …)
    let replaced: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // 4. Collapse multiple underscores
    let mut out = String::with_capacity(replaced.len());
    for c in replaced.chars() {
        if c == '_' && out.ends_with('_') {
            continue;
        }
        out.push(c);
    }
    // 5. Trim leading/trailing underscores
    out.trim_matches('_').to_string()
}

/// Mints an assigned repository record id: `repo:<ULID>` (WQ-13 B1).
///
/// The id is opaque, orderable and assigned once; it is never derived from a
/// name, a folder or a remote. The ULID crate is already in the workspace
/// lockfile.
pub fn new_repo_id() -> String {
    format_record_id(REPO, &ulid::Ulid::new().to_string())
}

/// True when `id` is an assigned `repo:<ULID>` record id.
///
/// Accepts the canonical wrapped form (`repo:⟨01...⟩`) and the bare form
/// (`repo:01...`). The key must be a 26-character Crockford-base32 ULID.
pub fn is_repo_id(id: &str) -> bool {
    is_ulid_record_id(id, REPO)
}

/// Mints a first-class session record id: `session:<ULID>` (WQ-13 B2).
///
/// A session is the conversation (D2): the id is assigned once, never derived
/// from the harness external id, so two harnesses reusing one external id can
/// never share a row.
pub fn new_session_id() -> String {
    format_record_id(SESSION, &ulid::Ulid::new().to_string())
}

/// True when `id` is an assigned `session:<ULID>` record id.
pub fn is_session_id(id: &str) -> bool {
    is_ulid_record_id(id, SESSION)
}

/// Mints a scope record id: `scope:<ULID>` (WQ-13 B3).
///
/// The id is assigned once and never derived from the scope name: the name is
/// the idempotency key of the automatic home scope (`home:<repo-ulid>`), not an
/// identity. `scope` is a first-class grouping (D4/D5), distinct from the
/// free-text `memory_cluster.scope` field.
pub fn new_scope_id() -> String {
    format_record_id(SCOPE, &ulid::Ulid::new().to_string())
}

/// True when `id` is an assigned `scope:<ULID>` record id.
pub fn is_scope_id(id: &str) -> bool {
    is_ulid_record_id(id, SCOPE)
}

/// Canonicalizes a **repo record reference** and returns `None` for anything
/// that is not one (WQ-13 B6).
///
/// Accepts the assigned `repo:<ULID>` form and a legacy `repo:<slug>` row id
/// (an existing record reference, never a derivation): the key is unwrapped
/// and re-rendered with [`format_record_id`], so `repo:01…` and
/// `repo:⟨01…⟩` are the same reference. A display name is **not** an identity
/// and yields `None`; callers must resolve it through the store-backed
/// resolver before asking for a record id.
pub fn canonical_repo_ref(value: &str) -> Option<String> {
    let value = value.trim();
    let key = value.strip_prefix("repo:")?;
    if !is_safe_record_id(value) {
        return None;
    }
    let key = key.trim();
    let key = key
        .strip_prefix('⟨')
        .and_then(|key| key.strip_suffix('⟩'))
        .unwrap_or(key);
    if key.is_empty() {
        return None;
    }
    Some(format_record_id(REPO, key))
}

fn is_ulid_record_id(id: &str, table_name: &str) -> bool {
    let id = id.trim();
    let Some((table, key)) = id.split_once(':') else {
        return false;
    };
    if table != table_name {
        return false;
    }
    let key = key.trim();
    let key = key
        .strip_prefix('⟨')
        .and_then(|key| key.strip_suffix('⟩'))
        .unwrap_or(key);
    key.len() == 26 && ulid::Ulid::from_string(key).is_ok()
}

/// Escapes a string for use in a SurrealDB single-quoted string literal.
///
/// Prefer bound variables (`Executor::smart_query`) for all content-bearing
/// values — this helper covers only identifiers and legacy parity paths.
pub fn escape_sql(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

/// Converts SurrealDB driver ID values (string, map, or record struct) into a
/// record ID string, accepting every legacy shape (Q3).
///
/// Returns an empty string for `NONE`/`NULL` and for shapes without an ID.
pub fn coerce_record_id(raw: &Value) -> String {
    match raw {
        Value::None | Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::RecordId(r) => record_id_to_plain(r),
        Value::Object(o) => coerce_record_id_map(o),
        _ => raw.to_sql(),
    }
}

fn coerce_record_id_map(map: &surrealdb::types::Object) -> String {
    let mut id_val = map
        .get("id")
        .and_then(Value::as_string)
        .cloned()
        .unwrap_or_default();
    if id_val.is_empty() {
        id_val = map
            .get("ID")
            .and_then(Value::as_string)
            .cloned()
            .unwrap_or_default();
    }
    if id_val.is_empty() {
        return String::new();
    }
    if id_val.contains(':') {
        return id_val;
    }
    let mut tb = map
        .get("tb")
        .and_then(Value::as_string)
        .cloned()
        .unwrap_or_default();
    if tb.is_empty() {
        tb = map
            .get("table")
            .and_then(Value::as_string)
            .cloned()
            .unwrap_or_default();
    }
    if tb.is_empty() {
        tb = map
            .get("Table")
            .and_then(Value::as_string)
            .cloned()
            .unwrap_or_default();
    }
    if !tb.is_empty() {
        format!("{tb}:{id_val}")
    } else {
        id_val
    }
}

/// Renders a decoded record as the plain (unwrapped) `table:id` form, mirroring
/// the `CoerceRecordID` struct path (`table + ":" + id`).
pub fn record_id_to_plain(record: &RecordId) -> String {
    match &record.key {
        RecordIdKey::Number(n) => format!("{}:{n}", record.table),
        RecordIdKey::Array(arr) => format!("{}:{}", record.table, arr.to_sql()),
        RecordIdKey::String(s) => format!("{}:{s}", record.table),
        other => format!("{}:{}", record.table, other.to_sql()),
    }
}

/// Detects IDs that are purely numeric, which don't need bracket wrapping.
fn is_numeric_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

// safeRecordIDTable matches a Surreal table name segment.
fn safe_record_id_table() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new("^[a-z][a-z0-9_]*$").expect("static regex"))
}

// safeRecordIDKey matches the ID segment (optionally angle-bracket or
// backtick wrapped — 4.0 renders wrapped keys with backticks).
fn safe_record_id_key() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new("^(?:⟨)?[a-zA-Z0-9_.-]+(?:⟩)?$|^`[^`]*`$").expect("static regex")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use surrealdb::types::Object;

    #[test]
    fn assigned_repo_ids_are_ulids_and_pass_through() {
        let id = new_repo_id();
        assert!(id.starts_with("repo:⟨"), "wrapped id: {id}");
        assert!(id.ends_with('⟩'), "wrapped id: {id}");
        assert!(is_repo_id(&id));
        assert_ne!(id, new_repo_id(), "every mint is unique");
        // A caller that already holds the assigned id never re-derives it.
        assert_eq!(canonical_repo_ref(&id).as_deref(), Some(id.as_str()));
    }

    #[test]
    fn canonical_repo_ref_accepts_assigned_and_legacy_record_ids() {
        let id = new_repo_id();
        let key = id
            .trim_start_matches("repo:")
            .trim_matches(|c| c == '⟨' || c == '⟩');
        // Bare and wrapped renderings canonicalize to the same reference.
        assert_eq!(canonical_repo_ref(&format!("repo:{key}")), Some(id.clone()));
        assert_eq!(canonical_repo_ref(&id), Some(id.clone()));
        // A legacy row id is an existing reference, not a derivation.
        assert_eq!(
            canonical_repo_ref("repo:⟨acme_widget⟩").as_deref(),
            Some("repo:⟨acme_widget⟩")
        );
        // A display name, another table and an empty value are not repo ids.
        assert_eq!(canonical_repo_ref("Acme Widget"), None);
        assert_eq!(canonical_repo_ref("Ibis Assistant"), None);
        assert_eq!(canonical_repo_ref("memory:⟨m1⟩"), None);
        assert_eq!(canonical_repo_ref("repo:"), None);
        assert_eq!(canonical_repo_ref(""), None);
    }

    #[test]
    fn legacy_repo_ids_are_not_assigned() {
        assert!(!is_repo_id("repo:⟨acme_widget⟩"));
        assert!(!is_repo_id("repo:⟨acme_widget_deadbeef⟩"));
        assert!(!is_repo_id("memory:⟨m1⟩"));
        assert!(!is_repo_id(""));
        assert!(!is_repo_id("repo:⟨not-a-ulid⟩"));
    }

    #[test]
    fn assigned_session_ids_are_ulids_and_distinct_from_repo_ids() {
        let id = new_session_id();
        assert!(id.starts_with("session:⟨"), "wrapped id: {id}");
        assert!(id.ends_with('⟩'), "wrapped id: {id}");
        assert!(is_session_id(&id));
        assert_ne!(id, new_session_id(), "every mint is unique");
        assert!(!is_repo_id(&id), "a session id is not a repo id");
        assert!(
            !is_session_id(&new_repo_id()),
            "a repo id is not a session id"
        );
        // Bare (unwrapped) rendering is accepted too.
        let key = id
            .trim_start_matches("session:")
            .trim_matches(|c| c == '⟨' || c == '⟩');
        assert!(is_session_id(&format!("session:{key}")));
        assert!(!is_session_id("session:⟨not-a-ulid⟩"));
        assert!(!is_session_id("session:"));
    }

    #[test]
    fn assigned_scope_ids_are_ulids_and_distinct_from_repo_and_session_ids() {
        let id = new_scope_id();
        assert!(id.starts_with("scope:⟨"), "wrapped id: {id}");
        assert!(id.ends_with('⟩'), "wrapped id: {id}");
        assert!(is_scope_id(&id));
        assert_ne!(id, new_scope_id(), "every mint is unique");
        assert!(!is_repo_id(&id), "a scope id is not a repo id");
        assert!(!is_session_id(&id), "a scope id is not a session id");
        assert!(
            !is_scope_id(&new_repo_id()) && !is_scope_id(&new_session_id()),
            "only a scope id is a scope id"
        );
        // Bare (unwrapped) rendering is accepted too.
        let key = id
            .trim_start_matches("scope:")
            .trim_matches(|c| c == '⟨' || c == '⟩');
        assert!(is_scope_id(&format!("scope:{key}")));
        assert!(!is_scope_id("scope:⟨not-a-ulid⟩"));
        assert!(!is_scope_id("scope:"));
    }

    #[test]
    fn test_sanitize_id() {
        let tests = [
            ("simple.txt", "simple_txt"),
            ("path/to/file.go", "path_to_file_go"),
            ("weird char's", "weird_chars"),
            ("file-with-dashes", "file_with_dashes"),
            (
                "app_docs_{scheda_view_=>_schede_views}",
                "app_docs_scheda_view_schede_views",
            ),
            ("c:\\Users\\Foo\\Code.cs", "c_users_foo_code_cs"),
            ("key=value", "key_value"),
            ("pointer->value", "pointer_value"),
            ("__start_end__", "start_end"),
        ];
        for (input, expected) in tests {
            assert_eq!(sanitize_id(input), expected, "sanitize_id({input:?})");
        }
    }

    #[test]
    fn test_split_record_id_list() {
        // A composite array id is one entry even though it contains a comma.
        let refs = split_record_id_list(
            "source_file:[repo:acme, 'src/calculator.py'], commit:abc, source_file:[repo:acme, 'src/a,b.py']",
        );
        assert_eq!(
            refs,
            vec![
                "source_file:[repo:acme, 'src/calculator.py']".to_string(),
                "commit:abc".to_string(),
                "source_file:[repo:acme, 'src/a,b.py']".to_string(),
            ]
        );
        // Empty and whitespace-only input yields no refs.
        assert!(split_record_id_list("").is_empty());
        assert!(split_record_id_list(" , , ").is_empty());
        // A simple list still splits.
        assert_eq!(
            split_record_id_list("memory:a,memory:b"),
            vec!["memory:a".to_string(), "memory:b".to_string()]
        );
        // The canonical source_file array id is one safe record reference.
        let id = "source_file:[repo:ibis_test, 'src/calculator.py']";
        assert_eq!(split_record_id_list(id), vec![id.to_string()]);
        assert!(
            is_safe_record_id(id),
            "the canonical array id must be interpolable"
        );
    }

    #[test]
    fn test_escape_sql() {
        let tests = [
            ("simple string", "simple string"),
            ("It's a test", "It\\'s a test"),
            ("C:\\Path\\To\\File", "C:\\\\Path\\\\To\\\\File"),
            ("Line 1\nLine 2", "Line 1\\nLine 2"),
            ("Mixed: 'C:\\test\n'", "Mixed: \\'C:\\\\test\\n\\'"),
        ];
        for (input, expected) in tests {
            assert_eq!(escape_sql(input), expected, "escape_sql({input:?})");
        }
    }

    #[test]
    fn test_format_record_id() {
        let tests = [
            (
                "source_file",
                "extensionmethods_cs",
                "source_file:⟨extensionmethods_cs⟩",
            ),
            ("error_type", "abc", "error_type:⟨abc⟩"),
            ("", "table:id", "table:⟨id⟩"),
            ("issue", "42", "issue:42"),
            ("issue", "925", "issue:925"),
            ("commit", "99", "commit:⟨99⟩"),
            ("repo", "repo:⟨alpha⟩", "repo:⟨alpha⟩"),
            ("repo", "repo:alpha", "repo:⟨alpha⟩"),
            ("issue", "issue:77", "issue:77"),
            // Already-wrapped bare key: never double-wrapped.
            (
                "source_file",
                "⟨test-repo_secret.go⟩",
                "source_file:⟨test-repo_secret.go⟩",
            ),
        ];
        for (table, id, expected) in tests {
            assert_eq!(
                format_record_id(table, id),
                expected,
                "format({table:?}, {id:?})"
            );
        }
    }

    #[test]
    fn test_is_safe_record_id() {
        let ok = ["commit:abc123", "file:⟨main_go⟩", "issue:42"];
        let bad = [
            "",
            "nocolon",
            "x; DELETE repo;",
            "a:b c",
            "a:'b'",
            "DROP TABLE:x",
        ];
        for id in ok {
            assert!(
                is_safe_record_id(id),
                "IsSafeRecordID({id:?}) = false; want true"
            );
        }
        for id in bad {
            assert!(
                !is_safe_record_id(id),
                "IsSafeRecordID({id:?}) = true; want false"
            );
        }
    }

    #[test]
    fn test_coerce_record_id() {
        let tests: Vec<(&str, Value, &str)> = vec![
            ("string", Value::from_t("file_chunk:abc"), "file_chunk:abc"),
            (
                "map full",
                obj_str([("id", "file_chunk:abc")]),
                "file_chunk:abc",
            ),
            (
                "map tb+id",
                obj_str([("tb", "file_chunk"), ("id", "abc")]),
                "file_chunk:abc",
            ),
            (
                "map Table+ID",
                obj_str([("Table", "file_chunk"), ("ID", "abc")]),
                "file_chunk:abc",
            ),
            ("map empty", obj_str([("other", "x")]), ""),
            ("nil", Value::None, ""),
        ];
        for (name, raw, want) in tests {
            assert_eq!(coerce_record_id(&raw), want, "{name}: CoerceRecordID()");
        }
        // Surreal models.RecordID-like decoded value
        let record = RecordId::new("file_chunk", "xyz");
        assert_eq!(coerce_record_id(&Value::RecordId(record)), "file_chunk:xyz");
        // Must not recurse infinitely on maps that miss id
        let nested = obj_value([("nested", obj_str([("id", "x")]))]);
        assert_eq!(coerce_record_id(&nested), "");
    }

    #[test]
    fn test_format_record() {
        let angled = RecordId::new("memory", "ws_abc");
        assert_eq!(format_record(&angled), "memory:⟨ws_abc⟩");
        let numeric = RecordId::new("issue", RecordIdKey::Number(42));
        assert_eq!(format_record(&numeric), "issue:42");
    }

    #[test]
    fn test_source_file_id_and_file_chunk_id() {
        // F02 lossless: the path component is the raw repo-relative path,
        // rendered by the SDK (repo keys stay sanitized per the repo-record
        // convention; `to_sql` renders bare keys unwrapped).
        let fid = source_file_id("repo:⟨alpha⟩", "src/Main.rs");
        assert_eq!(fid, "source_file:[repo:alpha, 'src/Main.rs']");
        // Bare repo name sanitizes like any repo record key.
        assert_eq!(
            source_file_id("Alpha", "src/Main.rs"),
            "source_file:[repo:alpha, 'src/Main.rs']"
        );
        let cid = file_chunk_id(&fid, 42);
        assert_eq!(
            cid,
            "file_chunk:[source_file:[repo:alpha, 'src/Main.rs'], 42]"
        );
    }

    /// F02: distinct paths produce distinct ids; case, spaces, Unicode and
    /// special characters survive; backslashes normalize to forward slashes.
    #[test]
    fn test_source_file_id_is_lossless() {
        let cases = [
            ("src/a-b.rs", "source_file:[repo:alpha, 'src/a-b.rs']"),
            ("src/a/b.rs", "source_file:[repo:alpha, 'src/a/b.rs']"),
            ("Foo.rs", "source_file:[repo:alpha, 'Foo.rs']"),
            ("foo.rs", "source_file:[repo:alpha, 'foo.rs']"),
            (
                "uni-code_éà漢字.rs",
                "source_file:[repo:alpha, 'uni-code_éà漢字.rs']",
            ),
            ("comma,file.rs", "source_file:[repo:alpha, 'comma,file.rs']"),
            ("brk[et].rs", "source_file:[repo:alpha, 'brk[et].rs']"),
        ];
        for (path, want) in cases {
            assert_eq!(source_file_id("alpha", path), want, "{path}");
        }
        // Windows separators normalize; case is preserved.
        assert_eq!(
            source_file_id("alpha", "src\\Main.rs"),
            source_file_id("alpha", "src/Main.rs")
        );
        // Backslashes are separators and normalize; quotes switch the literal
        // form; newlines/tabs escape as \n/\t.
        assert_eq!(
            source_file_id("alpha", "back\\slash.rs"),
            "source_file:[repo:alpha, 'back/slash.rs']"
        );
        assert_eq!(
            source_file_id("alpha", "a\nb.rs"),
            "source_file:[repo:alpha, 'a\\nb.rs']"
        );
        // Every rendering stays validator-safe.
        for path in [
            "src/a-b.rs",
            "src/a/b.rs",
            "Foo.rs",
            "foo.rs",
            "with space's file.rs",
            "uni-code_éà漢字.rs",
            "back\\slash.rs",
            "a\nb.rs",
            "tab\there.rs",
            "he said \"hi\".rs",
            "close'; DELETE repo; --",
            "brk[et].rs",
            "comma,file.rs",
        ] {
            let id = source_file_id("alpha", path);
            assert!(is_safe_record_id(&id), "safe({id:?}) = false; want true");
            assert!(is_safe_record_id(&file_chunk_id(&id, 7)));
        }
    }

    #[test]
    fn test_is_safe_record_id_array_forms() {
        let ok = [
            "source_file:[repo:⟨alpha⟩, 'src_main_rs']",
            "file_chunk:[source_file:[repo:⟨alpha⟩, 'src_main_rs'], 42]",
            "source_file:[repo:alpha, 'x']",
            "file_chunk:[source_file:[repo:⟨alpha⟩, 'src_main_rs'], 0]",
            // F02: raw paths inside quoted components.
            "source_file:[repo:alpha, 'src/a-b.rs']",
            "source_file:[repo:alpha, \"with space's file.rs\"]",
            "source_file:[repo:alpha, 'comma,file.rs']",
            "source_file:[repo:alpha, 'back\\\\slash.rs']",
            "source_file:[repo:alpha, 'a\\nb.rs']",
            "source_file:[repo:alpha, \"close'; DELETE repo; --\"]",
        ];
        let bad = [
            "source_file:[repo:⟨alpha⟩, 'x'; DELETE repo]",
            "file_chunk:[source_file:[repo:⟨alpha⟩, 'x'], 42",
            "source_file:[repo:⟨alpha⟩, 'x',]",
            "source_file:[repo:`a`, 'x'] DROP",
            // Unescaped quote inside a single-quoted literal.
            "source_file:[repo:alpha, 'it's']",
            // Dangling escape.
            "source_file:[repo:alpha, 'x\\']",
            // Raw newline inside the literal.
            "source_file:[repo:alpha, 'a\nb.rs']",
            // Unclosed quote.
            "source_file:[repo:alpha, 'x]",
        ];
        for id in ok {
            assert!(is_safe_record_id(id), "safe({id:?}) = false; want true");
        }
        for id in bad {
            assert!(!is_safe_record_id(id), "safe({id:?}) = true; want false");
        }
    }

    #[test]
    fn test_is_safe_record_id_backtick_keys() {
        assert!(is_safe_record_id("repo:`123`"));
        assert!(!is_safe_record_id("repo:`1` DROP"));
    }

    #[test]
    fn repo_identity_has_no_name_derivation() {
        // WQ-13 B6: the legacy/semantic helpers are gone. A display name is
        // never an id; only an existing record reference canonicalizes.
        assert_eq!(canonical_repo_ref("Acme Widget"), None);
        assert_eq!(canonical_repo_ref("github.com/Acme/Widget"), None);
        assert_eq!(
            canonical_repo_ref("repo:github_com_acme_widget_deadbeef").as_deref(),
            Some("repo:⟨github_com_acme_widget_deadbeef⟩"),
            "a legacy record id passes through; it is not re-derived"
        );
    }

    fn obj_value(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
        let mut obj = Object::new();
        for (k, v) in pairs {
            obj.insert(k, v);
        }
        Value::Object(obj)
    }

    fn obj_str(pairs: impl IntoIterator<Item = (&'static str, &'static str)>) -> Value {
        obj_value(pairs.into_iter().map(|(k, v)| (k, Value::from_t(v))))
    }
}
