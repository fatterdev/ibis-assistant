//! WQ-11 T2.1 — deterministic log source and file identity.
//!
//! Spec §3.4:
//!
//! ```text
//! log_source = (project_key, source_id, version_ref)
//! log_file   = (log_source, file_name)
//! ```
//!
//! Before this task `log_file` was keyed by the **basename** only
//! (`log_file:⟨app_log⟩`): two projects with `app.log` shared one record and
//! overwrote each other's offset and project link. The identity now carries
//! the project and the source, so each file has its own offset record:
//!
//! ```text
//! log_source:⟨sha256(project_key|source_id|version_ref)[..16]⟩
//! log_file:⟨sanitize(project_key__source_id__file_name)⟩
//! ```
//!
//! The re-key is **non-destructive**: new files get the new identity, legacy
//! basename rows stay untouched, and the analyzer adopts a legacy offset only
//! when that row still points at the same path (see `LogAnalyzer`).
//!
//! `_ingest/<project>/<source>/<file>` keeps the T1.3 identity: the source
//! directory is the source id and the file name is the last component, which
//! produces exactly the previous `<project>__<source>__<file>` record id.
//!
//! `version_ref` stays `None` until T2.2 acquires it; the record id uses the
//! `-` sentinel so the identity is stable before the version is known.

use std::fmt::Write as _;

use ibis_db::ids::{format_record_id, sanitize_id};
use ibis_db::schema::names as schema;
use sha2::{Digest, Sha256};

/// Directory, directly under `logs_root`, that holds the logs Ibis owns
/// (WQ-11 §3.2: written by the spool drainer, rotated/retained by Ibis).
/// Application-owned logs live elsewhere under `logs_root`.
pub const INGEST_DIR: &str = "_ingest";

/// Version sentinel of a source whose version is not known yet (T2.2 fills
/// `version_ref`). It is part of the record id, never a display value.
pub const UNKNOWN_VERSION: &str = "-";

/// Fallback source id for a file without a usable stem.
pub const UNKNOWN_SOURCE: &str = "log";

/// Identity of one Ibis-owned file under
/// `<logs_root>/_ingest/<project>/<source>/<file>`.
///
/// `_ingest` basenames are deliberately repetitive — every source has its own
/// `<YYYY-MM-DD>.log` / `active.log` — while `log_file` (and therefore the
/// tailer resume offset) is keyed by a record id derived from the basename.
/// Using the basename alone would let two sources share one offset: the
/// shorter file would look truncated to the longer one, and lines would be
/// skipped or re-analyzed. The per-source directory is part of the identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestLogIdentity {
    /// Sanitized project directory (the on-disk identity, e.g. `acme_api`).
    pub project: String,
    /// Sanitized source directory (e.g. `orders.log`).
    pub source: String,
    /// File name inside the source directory (e.g. `2026-11-17.log`).
    pub file: String,
}

impl IngestLogIdentity {
    /// Record-id seed for `log_file`: `<project>__<source>__<file>`.
    ///
    /// Kept as the raw join (sanitized once by [`LogFileIdentity::record_id`])
    /// so the T1.3 `_ingest` ids are byte-for-byte unchanged.
    pub fn file_key(&self) -> String {
        format!("{}__{}__{}", self.project, self.source, self.file)
    }
}

/// Parses `<…>/_ingest/<project>/<source>/<file>` (both separators).
///
/// Returns `None` for app-owned logs — their identity is resolved from the
/// project and file name — and for any path that is not exactly one level of
/// project + source + file below `_ingest` (a deeper tree keeps the historical
/// basename identity rather than inventing a partial one).
pub fn ingest_log_identity(path: &str) -> Option<IngestLogIdentity> {
    let parts: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let index = parts.iter().rposition(|part| *part == INGEST_DIR)?;
    if parts.len() != index + 4 {
        return None;
    }
    Some(IngestLogIdentity {
        project: parts[index + 1].to_string(),
        source: parts[index + 2].to_string(),
        file: parts[index + 3].to_string(),
    })
}

/// `log_source = (project_key, source_id, version_ref)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogSourceIdentity {
    /// WQ-10 `project_key`; until T2.3 lands this is the sanitized project
    /// name (the same namespace the `project` record id uses).
    pub project_key: String,
    pub source_id: String,
    /// `None` = not acquired yet (T2.2); the id uses [`UNKNOWN_VERSION`].
    pub version_ref: Option<String>,
}

impl LogSourceIdentity {
    /// A source whose version is not known yet.
    pub fn new(project_key: impl Into<String>, source_id: impl Into<String>) -> Self {
        LogSourceIdentity {
            project_key: project_key.into(),
            source_id: source_id.into(),
            version_ref: None,
        }
    }

    /// The version component of the identity (`-` when unknown).
    pub fn version_key(&self) -> &str {
        self.version_ref
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .unwrap_or(UNKNOWN_VERSION)
    }

    /// Readable identity, hashed into the record id.
    pub fn anchor_key(&self) -> String {
        format!(
            "log_source:{}:{}:{}",
            self.project_key,
            self.source_id,
            self.version_key()
        )
    }

    /// `log_source:⟨sha256(anchor_key)[..16]⟩` — deterministic, so two
    /// clients resolving the same source converge on one row.
    pub fn record_id(&self) -> String {
        format_record_id(schema::LOG_SOURCE, &short_hash(&self.anchor_key()))
    }
}

/// `log_file = (log_source, file_name)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFileIdentity {
    pub source: LogSourceIdentity,
    pub file_name: String,
}

impl LogFileIdentity {
    /// Record-id seed: `<project_key>__<source_id>__<file_name>` for a source
    /// whose version is unknown (the T1.3-compatible form), or
    /// `<project_key>__<source_id>__<version_ref>__<file_name>` once T2.2 knows
    /// the version. The version is part of the `log_file` identity per spec
    /// §3.4 (`log_file = (log_source, file_name)`), so a new source-version
    /// gets a fresh record instead of silently rewriting the old one.
    pub fn file_key(&self) -> String {
        let version = self
            .source
            .version_ref
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty());
        match version {
            Some(version) => format!(
                "{}__{}__{}__{}",
                self.source.project_key, self.source.source_id, version, self.file_name
            ),
            None => format!(
                "{}__{}__{}",
                self.source.project_key, self.source.source_id, self.file_name
            ),
        }
    }

    /// The new identity: one record per `(log_source, file_name)`.
    pub fn record_id(&self) -> String {
        format_record_id(schema::LOG_FILE, &sanitize_id(&self.file_key()))
    }

    /// The pre-T2.1 basename identity, used only to adopt a legacy offset.
    pub fn legacy_record_id(&self) -> String {
        format_record_id(schema::LOG_FILE, &sanitize_id(&self.file_name))
    }
}

/// Resolves the identity of `path` for `project` (no explicit source).
pub fn resolve_log_identity(path: &str, project: &str) -> LogFileIdentity {
    resolve_log_identity_with_source(path, project, None)
}

/// Resolves the identity of `path` for `project`, with an optional explicit
/// `source_id` (T2.2's deterministic acquisition; an explicit value wins).
///
/// - `_ingest/<project>/<source>/<file>`: project/source/file from the path;
/// - app-owned logs: the project, the file stem as source id and the basename
///   as file name. Two projects with `app.log` therefore get distinct rows.
pub fn resolve_log_identity_with_source(
    path: &str,
    project: &str,
    source_id: Option<&str>,
) -> LogFileIdentity {
    if let Some(ingest) = ingest_log_identity(path) {
        let project_key = if project.trim().is_empty() {
            project_key(&ingest.project)
        } else {
            project_key(project)
        };
        let source = source_id
            .map(|source| source.trim())
            .filter(|source| !source.is_empty())
            .unwrap_or(ingest.source.as_str());
        return LogFileIdentity {
            source: LogSourceIdentity::new(project_key, source),
            file_name: ingest.file,
        };
    }
    let project_key = project_key(project);
    let file_name = file_name(path);
    let source = source_id
        .map(|source| source.trim())
        .filter(|source| !source.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| source_from_file_name(&file_name));
    LogFileIdentity {
        source: LogSourceIdentity::new(project_key, source),
        file_name,
    }
}

/// The WQ-10 `project_key` namespace: the sanitized project name (the same
/// value the `project` record id uses). WQ-10 T2.3 replaces this with the
/// semantic git-derived key; the field and its consumers stay unchanged.
pub fn project_key(project: &str) -> String {
    let key = sanitize_id(project.trim());
    if key.is_empty() {
        "unknown".to_string()
    } else {
        key
    }
}

/// Last path component (both separators); `log` for an empty path.
pub fn file_name(path: &str) -> String {
    let normalized = path.trim().replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or_default().trim();
    if base.is_empty() {
        UNKNOWN_SOURCE.to_string()
    } else {
        base.to_string()
    }
}

/// Source id of an app-owned log: the file stem (`app.log` -> `app`), the
/// whole name when there is no extension, [`UNKNOWN_SOURCE`] when empty.
pub fn source_from_file_name(file_name: &str) -> String {
    let stem = std::path::Path::new(file_name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = stem.trim();
    if stem.is_empty() {
        UNKNOWN_SOURCE.to_string()
    } else {
        stem.to_string()
    }
}

/// First 16 hex chars of SHA-256 (same width as the WQ-9 cluster ids).
fn short_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingest_identity_is_unchanged_from_t13() {
        let identity = ingest_log_identity("logs/_ingest/acme_api/orders.log/2026-11-17.log")
            .expect("ingest path");
        assert_eq!(identity.project, "acme_api");
        assert_eq!(identity.source, "orders.log");
        assert_eq!(identity.file, "2026-11-17.log");
        assert_eq!(identity.file_key(), "acme_api__orders.log__2026-11-17.log");

        let file = resolve_log_identity("logs/_ingest/acme_api/orders.log/2026-11-17.log", "");
        assert_eq!(
            file.record_id(),
            format_record_id(
                schema::LOG_FILE,
                &sanitize_id("acme_api__orders.log__2026-11-17.log")
            ),
            "the T1.3 _ingest offset record must survive the re-key"
        );
        assert_eq!(file.source.source_id, "orders.log");
        assert_eq!(
            file.source.project_key, "acme_api",
            "an empty project falls back to the _ingest path component"
        );
    }

    #[test]
    fn two_projects_with_the_same_app_log_get_distinct_records() {
        let acme = resolve_log_identity("logs/acme/app.log", "acme");
        let beta = resolve_log_identity("logs/beta/app.log", "beta");
        assert_ne!(acme.record_id(), beta.record_id());
        assert_eq!(acme.source.project_key, "acme");
        assert_eq!(beta.source.project_key, "beta");
        assert_eq!(acme.source.source_id, "app");
        assert_eq!(acme.file_name, "app.log");
        assert_ne!(acme.source.record_id(), beta.source.record_id());

        // Same project + same source + same file -> one stable identity.
        let again = resolve_log_identity("C:\\logs\\acme\\app.log", "acme");
        assert_eq!(again.record_id(), acme.record_id());
        assert_eq!(again.source.record_id(), acme.source.record_id());
    }

    #[test]
    fn explicit_source_overrides_the_stem() {
        let file = resolve_log_identity_with_source("logs/acme/app.log", "acme", Some("api@host"));
        assert_eq!(file.source.source_id, "api@host");
        let blank = resolve_log_identity_with_source("logs/acme/app.log", "acme", Some("  "));
        assert_eq!(blank.source.source_id, "app");
    }

    #[test]
    fn legacy_id_is_the_old_basename() {
        let file = resolve_log_identity("logs/acme/app.log", "acme");
        assert_eq!(
            file.legacy_record_id(),
            format_record_id(schema::LOG_FILE, &sanitize_id("app.log"))
        );
        assert_ne!(file.legacy_record_id(), file.record_id());
    }

    #[test]
    fn source_versions_change_the_log_source_and_the_file_key() {
        let mut source = LogSourceIdentity::new("acme", "orders");
        let first = source.record_id();
        let unversioned_file = LogFileIdentity {
            source: source.clone(),
            file_name: "orders.log".to_string(),
        };
        assert_eq!(
            unversioned_file.file_key(),
            "acme__orders__orders.log",
            "an unknown version keeps the T1.3-compatible file id"
        );

        source.version_ref = Some("v1.2.3".to_string());
        let second = source.record_id();
        assert_ne!(first, second, "version_ref is part of log_source");
        assert_eq!(source.version_key(), "v1.2.3");
        let versioned_file = LogFileIdentity {
            source: source.clone(),
            file_name: "orders.log".to_string(),
        };
        assert_eq!(
            versioned_file.file_key(),
            "acme__orders__v1.2.3__orders.log",
            "a known version is part of the log_file identity"
        );
        assert_ne!(
            versioned_file.record_id(),
            unversioned_file.record_id(),
            "a new source-version must not rewrite the previous file record"
        );

        source.version_ref = Some("  ".to_string());
        assert_eq!(source.version_key(), UNKNOWN_VERSION);
        assert_eq!(
            LogFileIdentity {
                source,
                file_name: "orders.log".to_string()
            }
            .file_key(),
            "acme__orders__orders.log"
        );
    }

    #[test]
    fn project_keys_are_sanitized_and_stable() {
        assert_eq!(project_key("Acme-API"), "acme_api");
        assert_eq!(project_key("  "), "unknown");
        assert_eq!(project_key("acme_api"), "acme_api");
    }

    #[test]
    fn path_helpers_handle_windows_and_bare_names() {
        assert_eq!(file_name("C:\\logs\\acme\\app.log"), "app.log");
        assert_eq!(file_name("app.log"), "app.log");
        assert_eq!(file_name(""), UNKNOWN_SOURCE);
        assert_eq!(source_from_file_name("app.log"), "app");
        assert_eq!(source_from_file_name("app"), "app");
        assert_eq!(source_from_file_name(""), UNKNOWN_SOURCE);
    }

    #[test]
    fn source_record_ids_are_safe_and_deterministic() {
        let source = LogSourceIdentity::new("acme", "orders.log");
        let id = source.record_id();
        assert!(id.starts_with("log_source:"), "{id}");
        assert!(ibis_db::ids::is_safe_record_id(&id), "{id}");
        assert_eq!(id, LogSourceIdentity::new("acme", "orders.log").record_id());
        assert_eq!(
            id.len(),
            "log_source:⟨".len() + 16 + "⟩".len(),
            "the hash is 16 hex chars inside the record-id wrapper"
        );
    }
}
