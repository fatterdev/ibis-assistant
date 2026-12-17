//! WQ-13 B3 — scopes, home membership and fork lineage.
//!
//! A **scope** is a first-class grouping of repositories and memories (D4/D5).
//! Every assigned repo owns exactly one automatic `home:<repo-ulid>` workspace
//! scope where it is `authority`; team scopes are independent N:M groupings
//! with a per-edge role (D3a). `member_of` is the single edge table
//! (`IN repo|memory OUT scope`), and `forked_from` is permanent lineage that a
//! later scope never consumes.
//!
//! The helpers here are store functions over a `&dyn Executor` (the boot
//! reconciliation and the repo-identity hook have no `SearchService`); they
//! own the graph, the roles and the lifecycle seam. B4 owns the query filters:
//! [`scope_ids_for_member`] is the reachable-scope query it will consume.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;
use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};

use ibis_db::executor::{Executor, Vars};
use ibis_db::ids::{format_record_id, is_repo_id, is_scope_id, new_scope_id};
use ibis_db::schema::names::{FORKED_FROM, MEMBER_OF, REPO, SCOPE};
use ibis_db::value::{Object, Value};

use crate::error::{Result, SearchError};
use crate::rows;

/// Lifecycle value shared by `scope.status` and `member_of.status` (D7).
pub const STATUS_ACTIVE: &str = "active";
/// Reversible archive: rows stay, queries exclude by default.
pub const STATUS_ARCHIVED: &str = "archived";
/// Tombstone: the row stays, queries never return it by default.
pub const STATUS_DELETED: &str = "deleted";

/// Prefix of the automatic home scope name (`home:<repo-ulid>`).
pub const HOME_SCOPE_PREFIX: &str = "home:";
/// The home scope kind (D4).
pub const HOME_SCOPE_KIND: &str = "workspace";
/// Batch size of the boot reconciliation.
pub const RECONCILE_BATCH: usize = 100;

/// The memory kinds that can be a claim in a cross-scope conflict (C4/D3).
pub const CONFLICT_CLAIM_KINDS: [&str; 3] = ["rule", "constraint", "decision"];
/// The detector contract version recorded in the task evidence.
pub const CONFLICT_DETECTOR_VERSION: &str = "wq13-c4.1";
/// Prefix of the conflict task subject and active key.
pub const CONFLICT_SUBJECT_PREFIX: &str = "conflict:";

/// Scope lifecycle (D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeStatus {
    Active,
    Archived,
    Deleted,
}

impl ScopeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ScopeStatus::Active => STATUS_ACTIVE,
            ScopeStatus::Archived => STATUS_ARCHIVED,
            ScopeStatus::Deleted => STATUS_DELETED,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            STATUS_ACTIVE => Some(ScopeStatus::Active),
            STATUS_ARCHIVED => Some(ScopeStatus::Archived),
            STATUS_DELETED => Some(ScopeStatus::Deleted),
            _ => None,
        }
    }
}

/// Per-edge role (D3/D3a): authority is relational, not a repo property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberRole {
    Authority,
    Member,
    Observer,
}

impl MemberRole {
    pub fn as_str(self) -> &'static str {
        match self {
            MemberRole::Authority => "authority",
            MemberRole::Member => "member",
            MemberRole::Observer => "observer",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "authority" => Some(MemberRole::Authority),
            "member" => Some(MemberRole::Member),
            "observer" => Some(MemberRole::Observer),
            _ => None,
        }
    }
}

/// One `scope` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub status: String,
}

/// One `member_of` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    pub id: String,
    pub member: String,
    pub scope: String,
    pub role: String,
    pub status: String,
}

/// Outcome of [`reconcile_home_scopes`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Assigned repos visited.
    pub repos: usize,
    /// Home scopes created by this pass.
    pub created: usize,
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 C4 — cross-scope conflict detection (D3/D3a)
// ─────────────────────────────────────────────────────────────────────────

/// One claim as it appears in the conflict task evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConflictClaim {
    /// The claim memory (`memory:<ulid>`).
    pub memory_id: String,
    /// The claim's owner repo (`memory.project`).
    pub owner_repo: String,
    /// The owner repo's role in the conflict scope (`authority`/`member`/
    /// `observer`, empty when the claim is reachable only through its memory
    /// edge).
    pub role: String,
    /// `repo`, `memory` or `both`: how the claim reached the scope.
    pub via: String,
    pub kind: String,
    pub title: String,
    /// The normalized title (the conflict key).
    pub key: String,
    /// The kind-specific `details` values (evidence, never identity).
    pub details: JsonValue,
    /// `sha256:<hex>` of the memory content.
    pub content_digest: String,
    /// Explicit outgoing `supersedes` edges.
    pub supersedes: Vec<String>,
    /// Explicit outgoing `derived_from` edges.
    pub derived_from: Vec<String>,
}

/// One detected conflict in one scope, ready to become a `memory_reflect`
/// task. Detection never writes; the caller enqueues the task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScopeConflict {
    pub scope: String,
    pub scope_name: String,
    pub key: String,
    pub kind: String,
    /// Every claim reachable in the scope, sorted by memory id.
    pub claims: Vec<ConflictClaim>,
    /// Every authority repo in the scope (not only the claimants).
    pub authorities: Vec<String>,
    /// The D3 default proposal; `None` when two or more authorities are
    /// involved (D3a) or the single authority has more than one claim.
    pub proposed_winner: Option<String>,
    pub detected_at: String,
    pub detector_version: String,
}

impl ScopeConflict {
    /// `conflict:<scope>:<key>` — the task subject and active-key suffix.
    pub fn subject(&self) -> String {
        format!("{CONFLICT_SUBJECT_PREFIX}{}:{}", self.scope, self.key)
    }

    /// The detection rationale recorded as `decision_reason`.
    pub fn reason(&self) -> String {
        let repos: BTreeSet<&str> = self
            .claims
            .iter()
            .map(|claim| claim.owner_repo.as_str())
            .collect();
        let claimant_authorities: BTreeSet<&str> = self
            .authorities
            .iter()
            .map(String::as_str)
            .filter(|authority| repos.contains(authority))
            .collect();
        let authority_list = claimant_authorities
            .iter()
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        match self.proposed_winner.as_deref() {
            Some(winner) => format!(
                "{} claim(s) share key {:?} (kind {}) in scope {}; the single authority \
                 ({authority_list}) proposes {winner} (D3)",
                self.claims.len(),
                self.key,
                self.kind,
                self.scope
            ),
            None if claimant_authorities.len() == 1 => format!(
                "{} claim(s) share key {:?} (kind {}) in scope {}; the single authority \
                 ({authority_list}) has more than one claim, so there is no default winner",
                self.claims.len(),
                self.key,
                self.kind,
                self.scope
            ),
            None => format!(
                "{} claim(s) share key {:?} (kind {}) in scope {}; {} authority claim(s) \
                 ({authority_list}) disagree, so there is no default winner (D3a)",
                self.claims.len(),
                self.key,
                self.kind,
                self.scope,
                claimant_authorities.len()
            ),
        }
    }

    /// The exact `decision_evidence` JSON of the task envelope.
    pub fn evidence_json(&self) -> String {
        let claims: Vec<JsonValue> = self
            .claims
            .iter()
            .map(|claim| {
                json!({
                    "memory_id": claim.memory_id,
                    "owner_repo": claim.owner_repo,
                    "role": claim.role,
                    "via": claim.via,
                    "kind": claim.kind,
                    "title": claim.title,
                    "key": claim.key,
                    "details": claim.details,
                    "content_digest": claim.content_digest,
                    "supersedes": claim.supersedes,
                    "derived_from": claim.derived_from,
                })
            })
            .collect();
        json!({
            "scope": self.scope,
            "scope_name": self.scope_name,
            "key": self.key,
            "kind": self.kind,
            "claims": claims,
            "authorities": self.authorities,
            "proposed_winner": self.proposed_winner,
            "detected_at": self.detected_at,
            "detector_version": self.detector_version,
        })
        .to_string()
    }
}

/// Outcome of one detection pass. Read-only: the caller enqueues the tasks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ConflictReport {
    /// Current claim rows scanned.
    pub claims_scanned: usize,
    /// Scopes that at least one claim reaches.
    pub scopes_scanned: usize,
    pub conflicts: Vec<ScopeConflict>,
}

/// The conflict key: trim, collapse whitespace, lowercase.
pub fn normalize_conflict_key(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// True when a memory kind can be a claim.
pub fn is_conflict_claim_kind(kind: &str) -> bool {
    let kind = kind.trim().to_lowercase();
    CONFLICT_CLAIM_KINDS.contains(&kind.as_str())
}

/// D3/D3a default proposal: exactly one claimant authority with exactly one
/// claim. Zero or two+ claimant authorities, or an authority with several
/// claims, have no default winner.
pub fn conflict_proposal(claims: &[ConflictClaim], authorities: &[String]) -> Option<String> {
    let authority_set: BTreeSet<&str> = authorities.iter().map(String::as_str).collect();
    let authority_claims: Vec<&ConflictClaim> = claims
        .iter()
        .filter(|claim| authority_set.contains(claim.owner_repo.as_str()))
        .collect();
    let repos: BTreeSet<&str> = authority_claims
        .iter()
        .map(|claim| claim.owner_repo.as_str())
        .collect();
    if repos.len() != 1 || authority_claims.len() != 1 {
        return None;
    }
    Some(authority_claims[0].memory_id.clone())
}

fn content_digest(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("sha256:{hex}")
}

// ─────────────────────────────────────────────────────────────────────────
// Pure helpers (the id/name contract, unit-tested without a store)
// ─────────────────────────────────────────────────────────────────────────

/// Canonical assigned `repo:<ulid>` id, or an explicit error.
fn require_repo_id(id: &str) -> Result<String> {
    if is_repo_id(id) {
        Ok(format_record_id(REPO, id.trim()))
    } else {
        Err(SearchError::other(format!(
            "not an assigned repo id: {id:?}"
        )))
    }
}

/// Canonical assigned `scope:<ulid>` id, or an explicit error.
fn require_scope_id(id: &str) -> Result<String> {
    if is_scope_id(id) {
        Ok(format_record_id(SCOPE, id.trim()))
    } else {
        Err(SearchError::other(format!(
            "not an assigned scope id: {id:?}"
        )))
    }
}

/// Canonical member id: an assigned repo or a memory record.
fn require_member_id(id: &str) -> Result<String> {
    if is_repo_id(id) {
        return Ok(format_record_id(REPO, id.trim()));
    }
    super::require_memory_record_id(id)?;
    Ok(format_record_id(super::TABLE_MEMORY, id.trim()))
}

/// The ULID of an assigned repo id (`repo:⟨01…⟩` → `01…`).
fn repo_ulid(repo_id: &str) -> Option<&str> {
    let key = repo_id.trim().strip_prefix("repo:")?;
    let key = key
        .strip_prefix('⟨')
        .and_then(|key| key.strip_suffix('⟩'))
        .unwrap_or(key);
    Some(key)
}

/// The automatic home scope name: `home:<repo-ulid>`.
///
/// The name is derived from the **assigned repo id**, never from the display
/// label or the folder (D4). A legacy/derived `repo:<slug>` is rejected: its
/// key is mutable, so it cannot name a stable home scope.
pub fn home_scope_name(repo_id: &str) -> Result<String> {
    let repo_id = require_repo_id(repo_id)?;
    let ulid = repo_ulid(&repo_id)
        .filter(|key| key.len() == 26)
        .ok_or_else(|| SearchError::other(format!("not an assigned repo id: {repo_id:?}")))?;
    Ok(format!("{HOME_SCOPE_PREFIX}{ulid}"))
}

/// True when `name` is an automatic home scope name.
pub fn is_home_scope_name(name: &str) -> bool {
    name.trim().starts_with(HOME_SCOPE_PREFIX)
}

/// D3/D3a default proposal: an authority wins only when **exactly one**
/// authority is involved. Zero or two+ authorities have no default winner.
pub fn default_authority(authorities: &[String]) -> Option<&str> {
    match authorities {
        [only] => Some(only.as_str()),
        _ => None,
    }
}

fn validate_scope_kind(kind: &str) -> Result<&'static str> {
    match kind.trim() {
        "workspace" => Ok("workspace"),
        "domain" => Ok("domain"),
        "initiative" => Ok("initiative"),
        other => Err(SearchError::other(format!(
            "invalid scope kind: {other:?} (workspace|domain|initiative)"
        ))),
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Row decoding
// ─────────────────────────────────────────────────────────────────────────

fn canonical_scope_id(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    format_record_id(SCOPE, raw)
}

fn canonical_member_id(raw: &str) -> String {
    let raw = raw.trim();
    match raw.split_once(':') {
        Some((table, _)) if table == REPO || table == super::TABLE_MEMORY => {
            format_record_id(table, raw)
        }
        _ => raw.to_string(),
    }
}

fn scope_from_row(row: &Object) -> Scope {
    Scope {
        id: canonical_scope_id(&rows::record_id(rows::field(row, "id"))),
        name: rows::scalar_string(rows::field(row, "name")),
        kind: rows::scalar_string(rows::field(row, "kind")),
        status: rows::scalar_string(rows::field(row, "status")),
    }
}

fn membership_from_row(row: &Object) -> Membership {
    Membership {
        id: rows::record_id(rows::field(row, "id")),
        member: canonical_member_id(&rows::record_id(rows::field(row, "in"))),
        scope: canonical_scope_id(&rows::record_id(rows::field(row, "out"))),
        role: rows::scalar_string(rows::field(row, "role")),
        status: rows::scalar_string(rows::field(row, "status")),
    }
}

async fn query_rows(db: &dyn Executor, sql: &str, vars: Vars) -> Result<Vec<Object>> {
    let outcome = db.smart_query(sql, vars).await?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows).into_iter().cloned().collect())
}

// ─────────────────────────────────────────────────────────────────────────
// Scope creation and lookup
// ─────────────────────────────────────────────────────────────────────────

/// Looks a scope up by its unique name.
pub async fn find_scope_by_name(db: &dyn Executor, name: &str) -> Result<Option<Scope>> {
    let mut vars = Vars::new();
    vars.insert("name".into(), Value::from_t(name.trim()));
    let rows = query_rows(
        db,
        &format!("SELECT id, name, kind, status FROM {SCOPE} WHERE name = $name LIMIT 1;"),
        vars,
    )
    .await?;
    Ok(rows.first().map(scope_from_row))
}

/// Reads one scope row by id.
pub async fn get_scope(db: &dyn Executor, scope_id: &str) -> Result<Option<Scope>> {
    let scope_id = require_scope_id(scope_id)?;
    let rows = query_rows(
        db,
        &format!("SELECT id, name, kind, status FROM {scope_id} LIMIT 1;"),
        Vars::new(),
    )
    .await?;
    Ok(rows.first().map(scope_from_row))
}

async fn create_scope_row(
    db: &dyn Executor,
    scope_id: &str,
    name: &str,
    kind: &str,
    status: ScopeStatus,
) -> Result<()> {
    let scope_id = require_scope_id(scope_id)?;
    let kind = validate_scope_kind(kind)?;
    let mut vars = Vars::new();
    vars.insert("name".into(), Value::from_t(name.trim()));
    db.smart_query(
        &format!(
            "CREATE {scope_id} SET name = $name, kind = '{kind}', \
             status = '{}', created_at = time::now();",
            status.as_str()
        ),
        vars,
    )
    .await?;
    Ok(())
}

/// Creates (or returns) a named team scope. `home:` names are reserved for
/// [`ensure_home_scope`]; the name is the idempotency key, the id is a fresh
/// `scope:<ulid>`.
pub async fn create_scope(db: &dyn Executor, name: &str, kind: &str) -> Result<Scope> {
    let name = name.trim();
    if name.is_empty() {
        return Err(SearchError::other("scope name is required"));
    }
    if is_home_scope_name(name) {
        return Err(SearchError::other(
            "home scopes are created by ensure_home_scope; use a non-home name",
        ));
    }
    let kind = validate_scope_kind(kind)?;
    if let Some(existing) = find_scope_by_name(db, name).await? {
        return Ok(existing);
    }
    let id = new_scope_id();
    match create_scope_row(db, &id, name, kind, ScopeStatus::Active).await {
        Ok(()) => Ok(Scope {
            id,
            name: name.to_string(),
            kind: kind.to_string(),
            status: STATUS_ACTIVE.to_string(),
        }),
        Err(error) => {
            // A concurrent creator won the UNIQUE name: the same scope, not a
            // second one.
            if let Some(existing) = find_scope_by_name(db, name).await? {
                return Ok(existing);
            }
            Err(error)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Home scope
// ─────────────────────────────────────────────────────────────────────────

async fn read_repo_status(db: &dyn Executor, repo_id: &str) -> Result<ScopeStatus> {
    let rows = query_rows(
        db,
        &format!("SELECT status FROM {repo_id} LIMIT 1;"),
        Vars::new(),
    )
    .await?;
    let raw = rows
        .first()
        .map(|row| rows::scalar_string(rows::field(row, "status")))
        .unwrap_or_default();
    Ok(ScopeStatus::parse(&raw).unwrap_or(ScopeStatus::Active))
}

/// Creates the automatic home scope for an assigned repo, idempotently.
///
/// The scope name is `home:<repo-ulid>` (UNIQUE) and the repo edge is
/// `authority` (UNIQUE `(in, out)`), so a second call returns the same id.
/// A tombstoned/archived home scope is never reactivated: the repo lifecycle
/// owns that transition.
pub async fn ensure_home_scope(db: &dyn Executor, repo_id: &str) -> Result<String> {
    Ok(ensure_home_scope_inner(db, repo_id, None).await?.0)
}

async fn ensure_home_scope_inner(
    db: &dyn Executor,
    repo_id: &str,
    status: Option<ScopeStatus>,
) -> Result<(String, bool)> {
    let repo_id = require_repo_id(repo_id)?;
    let name = home_scope_name(&repo_id)?;

    if let Some(scope) = find_scope_by_name(db, &name).await? {
        // Preserve the scope's lifecycle: only a missing edge is repaired. No
        // repo read on the hot path: the existing scope already carries the
        // status the home edge must mirror.
        let edge_status = ScopeStatus::parse(&scope.status)
            .or(status)
            .unwrap_or(ScopeStatus::Active);
        ensure_membership_edge(db, &repo_id, &scope.id, MemberRole::Authority, edge_status).await?;
        return Ok((scope.id, false));
    }

    let status = match status {
        Some(status) => status,
        None => read_repo_status(db, &repo_id).await?,
    };
    let scope_id = new_scope_id();
    match create_scope_row(db, &scope_id, &name, HOME_SCOPE_KIND, status).await {
        Ok(()) => {
            ensure_membership_edge(db, &repo_id, &scope_id, MemberRole::Authority, status).await?;
            Ok((scope_id, true))
        }
        Err(error) => {
            // A concurrent creator won the UNIQUE name: adopt its row.
            if let Some(scope) = find_scope_by_name(db, &name).await? {
                let edge_status = ScopeStatus::parse(&scope.status).unwrap_or(status);
                ensure_membership_edge(db, &repo_id, &scope.id, MemberRole::Authority, edge_status)
                    .await?;
                return Ok((scope.id, false));
            }
            Err(error)
        }
    }
}

/// Boot reconciliation: creates the missing home scope for every assigned repo,
/// in id-ordered batches. Legacy (pre-B1) repo ids are skipped — their key is
/// mutable and cannot name a stable home scope (B6 removes them).
pub async fn reconcile_home_scopes(
    db: &dyn Executor,
    batch_size: usize,
) -> Result<ReconcileReport> {
    let batch = batch_size.max(1);
    let mut offset = 0usize;
    let mut report = ReconcileReport::default();
    loop {
        let mut vars = Vars::new();
        vars.insert("limit".into(), Value::from_t(batch as i64));
        vars.insert("offset".into(), Value::from_t(offset as i64));
        let rows = query_rows(
            db,
            &format!("SELECT id FROM {REPO} ORDER BY id LIMIT $limit START $offset;"),
            vars,
        )
        .await?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let repo_id = format_record_id(REPO, &rows::record_id(rows::field(row, "id")));
            if !is_repo_id(&repo_id) {
                tracing::debug!(
                    target: "repo_identity",
                    repo = %repo_id,
                    "home_scope_reconcile_skipped_legacy_repo"
                );
                continue;
            }
            match ensure_home_scope_inner(db, &repo_id, None).await {
                Ok((_, created)) => {
                    report.repos += 1;
                    if created {
                        report.created += 1;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        target: "repo_identity",
                        repo = %repo_id,
                        "home_scope_reconcile_failed: {error}"
                    );
                }
            }
        }
        if rows.len() < batch {
            break;
        }
        offset += rows.len();
    }
    Ok(report)
}

// ─────────────────────────────────────────────────────────────────────────
// Membership and roles
// ─────────────────────────────────────────────────────────────────────────

async fn find_membership(
    db: &dyn Executor,
    member: &str,
    scope: &str,
) -> Result<Option<Membership>> {
    let member = require_member_id(member)?;
    let scope = require_scope_id(scope)?;
    let rows = query_rows(
        db,
        &format!(
            "SELECT id, in, out, role, status FROM {MEMBER_OF} \
             WHERE in = {member} AND out = {scope} LIMIT 1;"
        ),
        Vars::new(),
    )
    .await?;
    Ok(rows.first().map(membership_from_row))
}

async fn relate_membership(
    db: &dyn Executor,
    member: &str,
    scope: &str,
    role: MemberRole,
    status: ScopeStatus,
) -> Result<()> {
    let member = require_member_id(member)?;
    let scope = require_scope_id(scope)?;
    db.smart_query(
        &format!(
            "RELATE {member}->{MEMBER_OF}->{scope} SET role = '{}', \
             status = '{}', created_at = time::now();",
            role.as_str(),
            status.as_str()
        ),
        Vars::new(),
    )
    .await?;
    Ok(())
}

/// Ensures one membership edge exists. An existing edge is never reactivated:
/// only its role is repaired (the home edge must stay `authority`).
async fn ensure_membership_edge(
    db: &dyn Executor,
    member: &str,
    scope: &str,
    role: MemberRole,
    status: ScopeStatus,
) -> Result<String> {
    let member = require_member_id(member)?;
    let scope = require_scope_id(scope)?;
    if let Some(existing) = find_membership(db, &member, &scope).await? {
        if existing.role != role.as_str() {
            db.smart_query(
                &format!("UPDATE {} SET role = '{}';", existing.id, role.as_str()),
                Vars::new(),
            )
            .await?;
        }
        return Ok(existing.id);
    }
    match relate_membership(db, &member, &scope, role, status).await {
        Ok(()) => {}
        Err(error) => {
            // A concurrent writer won the UNIQUE (in, out): adopt its edge and
            // still repair the role this call asked for.
            let Some(existing) = find_membership(db, &member, &scope).await? else {
                return Err(error);
            };
            if existing.role != role.as_str() {
                db.smart_query(
                    &format!("UPDATE {} SET role = '{}';", existing.id, role.as_str()),
                    Vars::new(),
                )
                .await?;
            }
            return Ok(existing.id);
        }
    }
    find_membership(db, &member, &scope)
        .await?
        .map(|membership| membership.id)
        .ok_or_else(|| SearchError::other("membership edge disappeared after RELATE"))
}

/// Adds (or updates) a membership edge with an explicit role. Re-adding an
/// archived edge reactivates it; a deleted scope refuses new members.
pub async fn add_membership(
    db: &dyn Executor,
    member_id: &str,
    scope_id: &str,
    role: MemberRole,
) -> Result<String> {
    let member = require_member_id(member_id)?;
    let scope = require_scope_id(scope_id)?;
    let scope_row = get_scope(db, &scope)
        .await?
        .ok_or_else(|| SearchError::other(format!("scope not found: {scope}")))?;
    if scope_row.status == STATUS_DELETED {
        return Err(SearchError::other(format!(
            "scope {scope} is deleted; a tombstone accepts no new members"
        )));
    }
    if scope_row.status == STATUS_ARCHIVED {
        return Err(SearchError::other(format!(
            "scope {scope} is archived; reactivate it before adding members"
        )));
    }
    if is_repo_id(&member)
        && scope_row.name == home_scope_name(&member)?
        && role != MemberRole::Authority
    {
        return Err(SearchError::other(
            "the home scope membership is authority and cannot be demoted",
        ));
    }
    if let Some(existing) = find_membership(db, &member, &scope).await? {
        db.smart_query(
            &format!(
                "UPDATE {} SET role = '{}', status = '{}';",
                existing.id,
                role.as_str(),
                STATUS_ACTIVE
            ),
            Vars::new(),
        )
        .await?;
        return Ok(existing.id);
    }
    match relate_membership(db, &member, &scope, role, ScopeStatus::Active).await {
        Ok(()) => {}
        Err(error) => {
            // A concurrent writer won the UNIQUE (in, out): adopt its edge and
            // still apply the role/status this explicit call asked for.
            let Some(existing) = find_membership(db, &member, &scope).await? else {
                return Err(error);
            };
            db.smart_query(
                &format!(
                    "UPDATE {} SET role = '{}', status = '{}';",
                    existing.id,
                    role.as_str(),
                    STATUS_ACTIVE
                ),
                Vars::new(),
            )
            .await?;
            return Ok(existing.id);
        }
    }
    find_membership(db, &member, &scope)
        .await?
        .map(|membership| membership.id)
        .ok_or_else(|| SearchError::other("membership edge disappeared after RELATE"))
}

/// Changes the role of an existing membership.
pub async fn set_member_role(
    db: &dyn Executor,
    member_id: &str,
    scope_id: &str,
    role: MemberRole,
) -> Result<()> {
    let member = require_member_id(member_id)?;
    let scope = require_scope_id(scope_id)?;
    let existing = find_membership(db, &member, &scope)
        .await?
        .ok_or_else(|| SearchError::other(format!("membership not found: {member} -> {scope}")))?;
    if is_repo_id(&member) {
        let scope_row = get_scope(db, &scope)
            .await?
            .ok_or_else(|| SearchError::other(format!("scope not found: {scope}")))?;
        if scope_row.name == home_scope_name(&member)? && role != MemberRole::Authority {
            return Err(SearchError::other(
                "the home scope membership is authority and cannot be demoted",
            ));
        }
    }
    db.smart_query(
        &format!("UPDATE {} SET role = '{}';", existing.id, role.as_str()),
        Vars::new(),
    )
    .await?;
    Ok(())
}

/// Reversible removal: archives the edge, keeping the history. The home
/// authority edge cannot be removed by hand (the repo lifecycle owns it).
pub async fn remove_membership(db: &dyn Executor, member_id: &str, scope_id: &str) -> Result<bool> {
    let member = require_member_id(member_id)?;
    let scope = require_scope_id(scope_id)?;
    let Some(existing) = find_membership(db, &member, &scope).await? else {
        return Ok(false);
    };
    if is_repo_id(&member) {
        let scope_row = get_scope(db, &scope)
            .await?
            .ok_or_else(|| SearchError::other(format!("scope not found: {scope}")))?;
        if scope_row.name == home_scope_name(&member)? {
            return Err(SearchError::other(
                "the home authority membership follows the repo lifecycle",
            ));
        }
    }
    db.smart_query(
        &format!("UPDATE {} SET status = '{}';", existing.id, STATUS_ARCHIVED),
        Vars::new(),
    )
    .await?;
    Ok(true)
}

/// Members of one scope (edges, with roles), newest last.
pub async fn members(
    db: &dyn Executor,
    scope_id: &str,
    include_archived: bool,
) -> Result<Vec<Membership>> {
    let scope = require_scope_id(scope_id)?;
    let status_filter = if include_archived {
        "status != 'deleted'"
    } else {
        "status = 'active'"
    };
    let rows = query_rows(
        db,
        &format!(
            "SELECT id, in, out, role, status FROM {MEMBER_OF} \
             WHERE out = {scope} AND {status_filter} ORDER BY created_at;"
        ),
        Vars::new(),
    )
    .await?;
    Ok(rows.iter().map(membership_from_row).collect())
}

/// Memberships of one repo/memory, newest last.
pub async fn memberships_for(
    db: &dyn Executor,
    member_id: &str,
    include_archived: bool,
) -> Result<Vec<Membership>> {
    let member = require_member_id(member_id)?;
    let status_filter = if include_archived {
        "status != 'deleted'"
    } else {
        "status = 'active'"
    };
    let rows = query_rows(
        db,
        &format!(
            "SELECT id, in, out, role, status FROM {MEMBER_OF} \
             WHERE in = {member} AND {status_filter} ORDER BY created_at;"
        ),
        Vars::new(),
    )
    .await?;
    Ok(rows.iter().map(membership_from_row).collect())
}

/// The `authorities(scope)` query: active `authority` members, ordered by edge
/// creation. Multiple authorities are legal (D3a); [`default_authority`] is
/// `None` unless exactly one is returned.
pub async fn authorities(db: &dyn Executor, scope_id: &str) -> Result<Vec<String>> {
    let scope = require_scope_id(scope_id)?;
    let rows = query_rows(
        db,
        &format!(
            "SELECT in FROM {MEMBER_OF} WHERE out = {scope} AND role = 'authority' \
             AND status = 'active' ORDER BY created_at;"
        ),
        Vars::new(),
    )
    .await?;
    Ok(rows
        .iter()
        .map(|row| canonical_member_id(&rows::record_id(rows::field(row, "in"))))
        .collect())
}

/// The reachable scopes of one repo/memory — the B4 status seam.
///
/// `include_archived = false` returns only active memberships into active
/// scopes; `true` returns active/archived memberships into active/archived
/// scopes. `deleted` is never returned (D7: a tombstone is not a normal
/// grouping). Order is edge creation order.
pub async fn scope_ids_for_member(
    db: &dyn Executor,
    member_id: &str,
    include_archived: bool,
) -> Result<Vec<String>> {
    let member = require_member_id(member_id)?;
    let (member_filter, scope_filter) = if include_archived {
        ("status != 'deleted'", "status != 'deleted'")
    } else {
        ("status = 'active'", "status = 'active'")
    };
    let rows = query_rows(
        db,
        &format!(
            "SELECT out FROM {MEMBER_OF} WHERE in = {member} AND {member_filter} \
             AND out IN (SELECT VALUE id FROM {SCOPE} WHERE {scope_filter}) \
             ORDER BY created_at;"
        ),
        Vars::new(),
    )
    .await?;
    Ok(rows
        .iter()
        .map(|row| canonical_scope_id(&rows::record_id(rows::field(row, "out"))))
        .collect())
}

/// The scope rows reachable from one repo/memory (same status seam as
/// [`scope_ids_for_member`]).
pub async fn scopes_for_member(
    db: &dyn Executor,
    member_id: &str,
    include_archived: bool,
) -> Result<Vec<Scope>> {
    let member = require_member_id(member_id)?;
    let (member_filter, scope_filter) = if include_archived {
        ("status != 'deleted'", "status != 'deleted'")
    } else {
        ("status = 'active'", "status = 'active'")
    };
    let rows = query_rows(
        db,
        &format!(
            "SELECT out.* FROM {MEMBER_OF} WHERE in = {member} AND {member_filter} \
             AND out IN (SELECT VALUE id FROM {SCOPE} WHERE {scope_filter}) \
             ORDER BY created_at;"
        ),
        Vars::new(),
    )
    .await?;
    Ok(rows.iter().map(scope_from_row).collect())
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 C4 — cross-scope conflict detection (read-only)
// ─────────────────────────────────────────────────────────────────────────

/// One decoded current claim row (before scope reachability).
struct ConflictCandidate {
    memory_id: String,
    owner_repo: String,
    kind: String,
    title: String,
    key: String,
    details: JsonValue,
    content_digest: String,
}

/// Active memberships used to compute a claim's reachable scope set.
#[derive(Default)]
struct ClaimMemberships {
    /// repo -> scope -> role
    repo: HashMap<String, HashMap<String, String>>,
    /// memory -> scopes
    memory: HashMap<String, BTreeSet<String>>,
}

impl ClaimMemberships {
    fn reachable(&self, claim: &ConflictCandidate) -> BTreeSet<String> {
        let mut scopes = BTreeSet::new();
        if let Some(repo_scopes) = self.repo.get(&claim.owner_repo) {
            scopes.extend(repo_scopes.keys().cloned());
        }
        if let Some(memory_scopes) = self.memory.get(&claim.memory_id) {
            scopes.extend(memory_scopes.iter().cloned());
        }
        scopes
    }

    fn role(&self, repo: &str, scope: &str) -> String {
        self.repo
            .get(repo)
            .and_then(|scopes| scopes.get(scope))
            .cloned()
            .unwrap_or_default()
    }

    fn via(&self, claim: &ConflictCandidate, scope: &str) -> &'static str {
        let repo = self
            .repo
            .get(&claim.owner_repo)
            .is_some_and(|scopes| scopes.contains_key(scope));
        let memory = self
            .memory
            .get(&claim.memory_id)
            .is_some_and(|scopes| scopes.contains(scope));
        match (repo, memory) {
            (true, true) => "both",
            (true, false) => "repo",
            (false, true) => "memory",
            (false, false) => "",
        }
    }
}

/// Claim edges, keyed by the claim memory id.
#[derive(Default)]
struct ClaimEdges {
    supersedes: HashMap<String, Vec<String>>,
    derived_from: HashMap<String, Vec<String>>,
}

fn inline_record_ids(table: &str, ids: &[String]) -> Result<String> {
    let mut seen = BTreeSet::new();
    let mut rendered = Vec::new();
    for id in ids {
        let id = format_record_id(table, id);
        if seen.insert(id.clone()) {
            rendered.push(id);
        }
    }
    Ok(rendered.join(", "))
}

fn inline_claim_members(claims: &[ConflictCandidate]) -> Result<String> {
    let mut seen = BTreeSet::new();
    let mut rendered = Vec::new();
    for claim in claims {
        if is_repo_id(&claim.owner_repo) {
            let id = format_record_id(REPO, &claim.owner_repo);
            if seen.insert(id.clone()) {
                rendered.push(id);
            }
        }
        super::require_memory_record_id(&claim.memory_id)?;
        let id = format_record_id(super::TABLE_MEMORY, &claim.memory_id);
        if seen.insert(id.clone()) {
            rendered.push(id);
        }
    }
    Ok(rendered.join(", "))
}

async fn read_conflict_claims(db: &dyn Executor) -> Result<Vec<ConflictCandidate>> {
    let rows = query_rows(
        db,
        "SELECT id, project, kind, title, content, details FROM memory \
         WHERE status = 'current' AND kind IN ['rule', 'constraint', 'decision'] \
         AND project != NONE;",
        Vars::new(),
    )
    .await?;
    let mut claims = Vec::new();
    for row in &rows {
        let memory_id = format_record_id(
            super::TABLE_MEMORY,
            &rows::record_id(rows::field(row, "id")),
        );
        if super::require_memory_record_id(&memory_id).is_err() {
            continue;
        }
        let owner_repo = format_record_id(REPO, &rows::record_id(rows::field(row, "project")));
        if !is_repo_id(&owner_repo) {
            continue;
        }
        let kind = rows::scalar_string(rows::field(row, "kind"))
            .trim()
            .to_lowercase();
        if !is_conflict_claim_kind(&kind) {
            continue;
        }
        let title = rows::scalar_string(rows::field(row, "title"));
        let key = normalize_conflict_key(&title);
        if key.is_empty() {
            // A title-less claim has no deterministic identity; it is not a
            // conflict key (and never a silent same-key collision).
            continue;
        }
        claims.push(ConflictCandidate {
            memory_id,
            owner_repo,
            kind,
            title,
            key,
            content_digest: content_digest(&rows::scalar_string(rows::field(row, "content"))),
            details: super::details::details_json_from_value(rows::field(row, "details")),
        });
    }
    Ok(claims)
}

async fn read_claim_memberships(
    db: &dyn Executor,
    claims: &[ConflictCandidate],
) -> Result<ClaimMemberships> {
    let mut memberships = ClaimMemberships::default();
    if claims.is_empty() {
        return Ok(memberships);
    }
    let members = inline_claim_members(claims)?;
    if members.is_empty() {
        return Ok(memberships);
    }
    let rows = query_rows(
        db,
        &format!(
            "SELECT in, out, role FROM {MEMBER_OF} WHERE in IN [{members}] \
             AND status = 'active' \
             AND out IN (SELECT VALUE id FROM {SCOPE} WHERE status = 'active');"
        ),
        Vars::new(),
    )
    .await?;
    for row in &rows {
        let member = canonical_member_id(&rows::record_id(rows::field(row, "in")));
        let scope = canonical_scope_id(&rows::record_id(rows::field(row, "out")));
        if member.is_empty() || scope.is_empty() {
            continue;
        }
        if is_repo_id(&member) {
            memberships
                .repo
                .entry(member)
                .or_default()
                .insert(scope, rows::scalar_string(rows::field(row, "role")));
        } else {
            memberships.memory.entry(member).or_default().insert(scope);
        }
    }
    Ok(memberships)
}

async fn read_claim_edges(db: &dyn Executor, claims: &[ConflictCandidate]) -> Result<ClaimEdges> {
    let mut edges = ClaimEdges::default();
    if claims.is_empty() {
        return Ok(edges);
    }
    let ids: Vec<String> = claims.iter().map(|claim| claim.memory_id.clone()).collect();
    let list = inline_record_ids(super::TABLE_MEMORY, &ids)?;
    if list.is_empty() {
        return Ok(edges);
    }
    edges.supersedes = read_claim_edge_table(db, "supersedes", &list).await?;
    edges.derived_from = read_claim_edge_table(db, "derived_from", &list).await?;
    for values in edges
        .supersedes
        .values_mut()
        .chain(edges.derived_from.values_mut())
    {
        values.sort();
        values.dedup();
    }
    Ok(edges)
}

async fn read_claim_edge_table(
    db: &dyn Executor,
    table: &str,
    list: &str,
) -> Result<HashMap<String, Vec<String>>> {
    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    let rows = query_rows(
        db,
        &format!("SELECT in, out FROM {table} WHERE in IN [{list}];"),
        Vars::new(),
    )
    .await?;
    for row in &rows {
        let source = format_record_id(
            super::TABLE_MEMORY,
            &rows::record_id(rows::field(row, "in")),
        );
        let target_id = rows::record_id(rows::field(row, "out"));
        if target_id.is_empty() {
            continue;
        }
        edges.entry(source).or_default().push(target_id);
    }
    Ok(edges)
}

async fn read_scope_authorities(
    db: &dyn Executor,
    scopes: &BTreeSet<String>,
) -> Result<HashMap<String, Vec<String>>> {
    let mut authorities: HashMap<String, Vec<String>> = HashMap::new();
    if scopes.is_empty() {
        return Ok(authorities);
    }
    let scope_ids: Vec<String> = scopes.iter().cloned().collect();
    let list = inline_record_ids(SCOPE, &scope_ids)?;
    let rows = query_rows(
        db,
        &format!(
            "SELECT in, out FROM {MEMBER_OF} WHERE role = 'authority' AND status = 'active' \
             AND out IN [{list}];"
        ),
        Vars::new(),
    )
    .await?;
    let mut seen: HashMap<String, BTreeSet<String>> = HashMap::new();
    for row in &rows {
        let member = canonical_member_id(&rows::record_id(rows::field(row, "in")));
        let scope = canonical_scope_id(&rows::record_id(rows::field(row, "out")));
        if !is_repo_id(&member) || scope.is_empty() {
            // A memory shared with an authority role is not a repo authority.
            continue;
        }
        seen.entry(scope).or_default().insert(member);
    }
    for (scope, members) in seen {
        authorities.insert(scope, members.into_iter().collect());
    }
    Ok(authorities)
}

async fn read_scope_names(
    db: &dyn Executor,
    scopes: &BTreeSet<String>,
) -> Result<HashMap<String, String>> {
    let mut names = HashMap::new();
    if scopes.is_empty() {
        return Ok(names);
    }
    let scope_ids: Vec<String> = scopes.iter().cloned().collect();
    let list = inline_record_ids(SCOPE, &scope_ids)?;
    let rows = query_rows(
        db,
        &format!("SELECT id, name FROM {SCOPE} WHERE id IN [{list}];"),
        Vars::new(),
    )
    .await?;
    for row in &rows {
        let id = canonical_scope_id(&rows::record_id(rows::field(row, "id")));
        if !id.is_empty() {
            names.insert(id, rows::scalar_string(rows::field(row, "name")));
        }
    }
    Ok(names)
}

/// Detects conflicting claims in every scope they share (D3/D3a).
///
/// A claim is a `current` memory of kind `rule`/`constraint`/`decision`. It is
/// reachable in a scope when its owner repo is an active member of the scope
/// (the home scope included) or the memory has an explicit active `member_of`
/// edge. A conflict is a `(scope, kind, normalized-title)` group with at least
/// two distinct owner repos and at least one claimant authority. The pass is
/// **read-only**: it returns the conflict set and the caller enqueues one
/// `memory_reflect` task per conflict.
pub async fn detect_scope_conflicts(db: &dyn Executor) -> Result<ConflictReport> {
    let claims = read_conflict_claims(db).await?;
    let mut report = ConflictReport {
        claims_scanned: claims.len(),
        ..Default::default()
    };
    if claims.is_empty() {
        return Ok(report);
    }
    let memberships = read_claim_memberships(db, &claims).await?;
    let edges = read_claim_edges(db, &claims).await?;

    // scope -> (kind, key) -> claims
    let mut groups: BTreeMap<String, BTreeMap<(String, String), Vec<ConflictClaim>>> =
        BTreeMap::new();
    let mut scopes = BTreeSet::new();
    for claim in &claims {
        let reachable = memberships.reachable(claim);
        for scope in &reachable {
            let via = memberships.via(claim, scope);
            if via.is_empty() {
                continue;
            }
            scopes.insert(scope.clone());
            groups
                .entry(scope.clone())
                .or_default()
                .entry((claim.kind.clone(), claim.key.clone()))
                .or_default()
                .push(ConflictClaim {
                    memory_id: claim.memory_id.clone(),
                    owner_repo: claim.owner_repo.clone(),
                    role: memberships.role(&claim.owner_repo, scope),
                    via: via.to_string(),
                    kind: claim.kind.clone(),
                    title: claim.title.clone(),
                    key: claim.key.clone(),
                    details: claim.details.clone(),
                    content_digest: claim.content_digest.clone(),
                    supersedes: edges
                        .supersedes
                        .get(&claim.memory_id)
                        .cloned()
                        .unwrap_or_default(),
                    derived_from: edges
                        .derived_from
                        .get(&claim.memory_id)
                        .cloned()
                        .unwrap_or_default(),
                });
        }
    }
    report.scopes_scanned = scopes.len();
    if groups.is_empty() {
        return Ok(report);
    }

    let authorities = read_scope_authorities(db, &scopes).await?;
    let scope_names = read_scope_names(db, &scopes).await?;
    let detected_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    for (scope, by_key) in groups {
        let scope_authorities = authorities.get(&scope).cloned().unwrap_or_default();
        for ((kind, key), mut claims) in by_key {
            let repos: BTreeSet<&str> = claims
                .iter()
                .map(|claim| claim.owner_repo.as_str())
                .collect();
            if claims.len() < 2 || repos.len() < 2 {
                continue;
            }
            let claimant_authorities: BTreeSet<&str> = scope_authorities
                .iter()
                .map(String::as_str)
                .filter(|authority| repos.contains(authority))
                .collect();
            if claimant_authorities.is_empty() {
                continue;
            }
            claims.sort_by(|a, b| a.memory_id.cmp(&b.memory_id));
            report.conflicts.push(ScopeConflict {
                scope: scope.clone(),
                scope_name: scope_names.get(&scope).cloned().unwrap_or_default(),
                key,
                kind,
                proposed_winner: conflict_proposal(&claims, &scope_authorities),
                claims,
                authorities: scope_authorities.clone(),
                detected_at: detected_at.clone(),
                detector_version: CONFLICT_DETECTOR_VERSION.to_string(),
            });
        }
    }
    report
        .conflicts
        .sort_by(|a, b| (&a.scope, &a.key, &a.kind).cmp(&(&b.scope, &b.key, &b.kind)));
    Ok(report)
}

/// Applies the existing C1 structural write to dependent memories: marks
/// `structural_state = 'changed'` (status stays `current`) and returns the
/// number of rows actually transitioned. The caller owns the F1-anchor
/// selection; this helper only performs the same write the C1 pass performs.
/// It never writes a tier, score, decay or edge.
pub async fn mark_structurally_changed(db: &dyn Executor, ids: &[String]) -> Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut rendered = Vec::new();
    for id in ids {
        super::require_memory_record_id(id)?;
        rendered.push(format_record_id(super::TABLE_MEMORY, id));
    }
    let outcome = db
        .smart_query(
            &format!(
                "UPDATE {} SET structural_state = 'changed', updated_at = time::now() \
                 WHERE id IN [{}] AND status = 'current' \
                 AND (structural_state IS NONE OR structural_state != 'changed') \
                 RETURN AFTER;",
                super::TABLE_MEMORY,
                rendered.join(", ")
            ),
            Vars::new(),
        )
        .await?;
    Ok(rows::normalize_rows(&outcome).unwrap_or_default().len())
}

// ─────────────────────────────────────────────────────────────────────────
// Lifecycle (D7)
// ─────────────────────────────────────────────────────────────────────────

async fn update_scope_row_status(
    db: &dyn Executor,
    scope_id: &str,
    status: ScopeStatus,
) -> Result<bool> {
    let scope = require_scope_id(scope_id)?;
    let Some(existing) = get_scope(db, &scope).await? else {
        return Ok(false);
    };
    if existing.status == status.as_str() {
        return Ok(false);
    }
    db.smart_query(
        &format!("UPDATE {scope} SET status = '{}';", status.as_str()),
        Vars::new(),
    )
    .await?;
    Ok(true)
}

async fn update_home_edge_status(
    db: &dyn Executor,
    repo_id: &str,
    scope_id: &str,
    status: ScopeStatus,
) -> Result<()> {
    if let Some(existing) = find_membership(db, repo_id, scope_id).await? {
        if existing.status != status.as_str() {
            db.smart_query(
                &format!("UPDATE {} SET status = '{}';", existing.id, status.as_str()),
                Vars::new(),
            )
            .await?;
        }
    }
    Ok(())
}

/// Sets a **team** scope's status. Home scopes are lifecycle children of the
/// repo: use [`set_repo_status`].
pub async fn set_scope_status(
    db: &dyn Executor,
    scope_id: &str,
    status: ScopeStatus,
) -> Result<bool> {
    let scope = require_scope_id(scope_id)?;
    let Some(existing) = get_scope(db, &scope).await? else {
        return Ok(false);
    };
    if is_home_scope_name(&existing.name) {
        return Err(SearchError::other(
            "the home scope lifecycle follows the repo; use set_repo_status",
        ));
    }
    update_scope_row_status(db, &scope, status).await
}

/// Archives a team scope (reversible; rows stay).
pub async fn archive_scope(db: &dyn Executor, scope_id: &str) -> Result<bool> {
    set_scope_status(db, scope_id, ScopeStatus::Archived).await
}

/// Tombstones a team scope (the row stays; queries exclude it).
pub async fn delete_scope(db: &dyn Executor, scope_id: &str) -> Result<bool> {
    set_scope_status(db, scope_id, ScopeStatus::Deleted).await
}

/// Explicit hard delete of a team scope and its memberships — the only
/// destructive scope operation. The home scope is excluded (repo reset owns
/// it).
pub async fn purge_scope(db: &dyn Executor, scope_id: &str) -> Result<bool> {
    let scope = require_scope_id(scope_id)?;
    let Some(existing) = get_scope(db, &scope).await? else {
        return Ok(false);
    };
    if is_home_scope_name(&existing.name) {
        return Err(SearchError::other(
            "the home scope is owned by the repo reset, not purge_scope",
        ));
    }
    db.smart_query(
        &format!(
            "BEGIN TRANSACTION;\n\
             DELETE {MEMBER_OF} WHERE out = {scope};\n\
             DELETE {scope};\n\
             COMMIT TRANSACTION;"
        ),
        Vars::new(),
    )
    .await?;
    Ok(true)
}

/// Updates the repo status and cascades it to the home scope and its
/// `authority` edge. Team scopes and team memberships are independent (D7).
pub async fn set_repo_status(
    db: &dyn Executor,
    repo_id: &str,
    status: ScopeStatus,
) -> Result<bool> {
    let repo_id = require_repo_id(repo_id)?;
    db.smart_query(
        &format!("UPDATE {repo_id} SET status = '{}';", status.as_str()),
        Vars::new(),
    )
    .await?;
    let name = home_scope_name(&repo_id)?;
    if let Some(scope) = find_scope_by_name(db, &name).await? {
        update_scope_row_status(db, &scope.id, status).await?;
        update_home_edge_status(db, &repo_id, &scope.id, status).await?;
    }
    Ok(true)
}

/// Archives a repo: the home scope follows, team scopes stay untouched.
pub async fn archive_repo(db: &dyn Executor, repo_id: &str) -> Result<bool> {
    set_repo_status(db, repo_id, ScopeStatus::Archived).await
}

/// Tombstones a repo: the home scope follows, lineage and team scopes stay.
pub async fn delete_repo(db: &dyn Executor, repo_id: &str) -> Result<bool> {
    set_repo_status(db, repo_id, ScopeStatus::Deleted).await
}

// ─────────────────────────────────────────────────────────────────────────
// Fork lineage (D5 — permanent, no status)
// ─────────────────────────────────────────────────────────────────────────

/// Records a permanent `repo -forked_from-> repo` edge, idempotently.
pub async fn record_fork(db: &dyn Executor, child_repo: &str, parent_repo: &str) -> Result<String> {
    let child = require_repo_id(child_repo)?;
    let parent = require_repo_id(parent_repo)?;
    if child == parent {
        return Err(SearchError::other("a repo cannot fork from itself"));
    }
    if let Some(existing) = find_fork(db, &child, &parent).await? {
        return Ok(existing);
    }
    match db
        .smart_query(
            &format!("RELATE {child}->{FORKED_FROM}->{parent};"),
            Vars::new(),
        )
        .await
    {
        Ok(_) => {}
        Err(error) => {
            if find_fork(db, &child, &parent).await?.is_none() {
                return Err(error.into());
            }
        }
    }
    find_fork(db, &child, &parent)
        .await?
        .ok_or_else(|| SearchError::other("fork edge disappeared after RELATE"))
}

async fn find_fork(db: &dyn Executor, child: &str, parent: &str) -> Result<Option<String>> {
    let child = require_repo_id(child)?;
    let parent = require_repo_id(parent)?;
    let rows = query_rows(
        db,
        &format!("SELECT id FROM {FORKED_FROM} WHERE in = {child} AND out = {parent} LIMIT 1;"),
        Vars::new(),
    )
    .await?;
    Ok(rows
        .first()
        .map(|row| rows::record_id(rows::field(row, "id"))))
}

/// The parents a repo was forked from (permanent lineage).
pub async fn fork_parents(db: &dyn Executor, child_repo: &str) -> Result<Vec<String>> {
    let child = require_repo_id(child_repo)?;
    let rows = query_rows(
        db,
        &format!("SELECT out FROM {FORKED_FROM} WHERE in = {child};"),
        Vars::new(),
    )
    .await?;
    Ok(rows
        .iter()
        .map(|row| format_record_id(REPO, &rows::record_id(rows::field(row, "out"))))
        .collect())
}

/// The children forked from a repo.
pub async fn fork_children(db: &dyn Executor, parent_repo: &str) -> Result<Vec<String>> {
    let parent = require_repo_id(parent_repo)?;
    let rows = query_rows(
        db,
        &format!("SELECT in FROM {FORKED_FROM} WHERE out = {parent};"),
        Vars::new(),
    )
    .await?;
    Ok(rows
        .iter()
        .map(|row| format_record_id(REPO, &rows::record_id(rows::field(row, "in"))))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_scope_name_uses_the_assigned_ulid_not_the_label() {
        let repo = ibis_db::ids::new_repo_id();
        assert!(is_repo_id(&repo), "{repo}");
        let name = home_scope_name(&repo).expect("home name");
        assert!(name.starts_with(HOME_SCOPE_PREFIX));
        assert_eq!(name.len(), HOME_SCOPE_PREFIX.len() + 26);
        assert!(!name.contains('⟨'));
        assert!(!name.contains('⟩'));
        assert!(is_home_scope_name(&name));
    }

    #[test]
    fn home_scope_name_rejects_legacy_and_unassigned_ids() {
        assert!(home_scope_name("repo:⟨acme_widget⟩").is_err());
        assert!(home_scope_name("acme_widget").is_err());
        assert!(home_scope_name("").is_err());
        assert!(home_scope_name("scope:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩").is_err());
    }

    #[test]
    fn default_authority_needs_exactly_one() {
        assert_eq!(default_authority(&[]), None);
        let one = vec!["repo:⟨a⟩".to_string()];
        assert_eq!(default_authority(&one), Some("repo:⟨a⟩"));
        let two = vec!["repo:⟨a⟩".to_string(), "repo:⟨b⟩".to_string()];
        assert_eq!(default_authority(&two), None);
    }

    #[test]
    fn roles_round_trip() {
        for role in [
            MemberRole::Authority,
            MemberRole::Member,
            MemberRole::Observer,
        ] {
            assert_eq!(MemberRole::parse(role.as_str()), Some(role));
        }
        assert_eq!(MemberRole::parse("owner"), None);
    }

    #[test]
    fn statuses_round_trip() {
        for status in [
            ScopeStatus::Active,
            ScopeStatus::Archived,
            ScopeStatus::Deleted,
        ] {
            assert_eq!(ScopeStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(ScopeStatus::parse("purged"), None);
    }

    fn claim(memory: &str, repo: &str) -> ConflictClaim {
        ConflictClaim {
            memory_id: memory.to_string(),
            owner_repo: repo.to_string(),
            role: "member".to_string(),
            via: "repo".to_string(),
            kind: "rule".to_string(),
            title: "Use Postgres".to_string(),
            key: "use postgres".to_string(),
            details: json!({"enforcement": "database choice"}),
            content_digest: content_digest("body"),
            supersedes: Vec::new(),
            derived_from: Vec::new(),
        }
    }

    #[test]
    fn conflict_key_trims_collapses_whitespace_and_lowercases() {
        assert_eq!(
            normalize_conflict_key("  Use   Postgres \n"),
            "use postgres"
        );
        assert_eq!(normalize_conflict_key("USE\tPOSTGRES"), "use postgres");
        assert_eq!(normalize_conflict_key("Use\nPostgres"), "use postgres");
        assert_eq!(normalize_conflict_key("   "), "");
    }

    #[test]
    fn conflict_claim_kinds_are_rule_constraint_decision() {
        for kind in CONFLICT_CLAIM_KINDS {
            assert!(is_conflict_claim_kind(kind));
            assert!(is_conflict_claim_kind(&kind.to_uppercase()));
        }
        assert!(!is_conflict_claim_kind("fact"));
        assert!(!is_conflict_claim_kind("gotcha"));
        assert!(!is_conflict_claim_kind(""));
    }

    #[test]
    fn conflict_proposal_needs_exactly_one_authority_claim() {
        let a = claim("memory:⟨a⟩", "repo:⟨a⟩");
        let b = claim("memory:⟨b⟩", "repo:⟨b⟩");
        let c = claim("memory:⟨c⟩", "repo:⟨c⟩");

        // One authority among the claimants: it is the default proposal.
        assert_eq!(
            conflict_proposal(&[a.clone(), b.clone()], &["repo:⟨a⟩".to_string()]),
            Some("memory:⟨a⟩".to_string())
        );
        // Two authorities: no default winner (D3a).
        assert_eq!(
            conflict_proposal(
                &[a.clone(), b.clone(), c.clone()],
                &["repo:⟨a⟩".to_string(), "repo:⟨c⟩".to_string()]
            ),
            None
        );
        // Zero authorities: no proposal (the caller does not even queue).
        assert_eq!(conflict_proposal(&[a.clone(), b.clone()], &[]), None);
        // One authority with two claims: ambiguous, no proposal.
        let a2 = claim("memory:⟨a2⟩", "repo:⟨a⟩");
        assert_eq!(
            conflict_proposal(&[a.clone(), a2, b.clone()], &["repo:⟨a⟩".to_string()]),
            None
        );
        // An authority in the scope that has no claim does not count.
        assert_eq!(
            conflict_proposal(&[a.clone(), b.clone()], &["repo:⟨z⟩".to_string()]),
            None
        );
    }

    #[test]
    fn conflict_evidence_lists_every_claim_field() {
        let conflict = ScopeConflict {
            scope: "scope:⟨s⟩".to_string(),
            scope_name: "team:core".to_string(),
            key: "use postgres".to_string(),
            kind: "rule".to_string(),
            claims: vec![
                claim("memory:⟨a⟩", "repo:⟨a⟩"),
                claim("memory:⟨b⟩", "repo:⟨b⟩"),
            ],
            authorities: vec!["repo:⟨a⟩".to_string()],
            proposed_winner: Some("memory:⟨a⟩".to_string()),
            detected_at: "2026-11-27T00:00:00.000Z".to_string(),
            detector_version: CONFLICT_DETECTOR_VERSION.to_string(),
        };
        assert_eq!(conflict.subject(), "conflict:scope:⟨s⟩:use postgres");
        let evidence: JsonValue =
            serde_json::from_str(&conflict.evidence_json()).expect("evidence JSON");
        assert_eq!(evidence["scope"], "scope:⟨s⟩");
        assert_eq!(evidence["scope_name"], "team:core");
        assert_eq!(evidence["key"], "use postgres");
        assert_eq!(evidence["kind"], "rule");
        assert_eq!(evidence["claims"].as_array().expect("claims").len(), 2);
        assert_eq!(evidence["claims"][0]["memory_id"], "memory:⟨a⟩");
        assert_eq!(evidence["claims"][0]["owner_repo"], "repo:⟨a⟩");
        assert_eq!(evidence["claims"][0]["role"], "member");
        assert_eq!(evidence["claims"][0]["via"], "repo");
        assert_eq!(evidence["claims"][0]["kind"], "rule");
        assert_eq!(evidence["claims"][0]["title"], "Use Postgres");
        assert_eq!(evidence["claims"][0]["key"], "use postgres");
        assert_eq!(
            evidence["claims"][0]["details"]["enforcement"],
            "database choice"
        );
        assert!(evidence["claims"][0]["content_digest"]
            .as_str()
            .expect("digest")
            .starts_with("sha256:"));
        assert!(evidence["claims"][0]["supersedes"].is_array());
        assert!(evidence["claims"][0]["derived_from"].is_array());
        assert_eq!(evidence["authorities"][0], "repo:⟨a⟩");
        assert_eq!(evidence["proposed_winner"], "memory:⟨a⟩");
        assert_eq!(evidence["detector_version"], CONFLICT_DETECTOR_VERSION);
        assert!(conflict.reason().contains("single authority"));
    }

    #[test]
    fn conflict_reason_names_the_authority_set() {
        let conflict = ScopeConflict {
            scope: "scope:⟨s⟩".to_string(),
            scope_name: "team:core".to_string(),
            key: "use postgres".to_string(),
            kind: "rule".to_string(),
            claims: vec![
                claim("memory:⟨a⟩", "repo:⟨a⟩"),
                claim("memory:⟨b⟩", "repo:⟨b⟩"),
            ],
            authorities: vec!["repo:⟨a⟩".to_string()],
            proposed_winner: None,
            detected_at: "2026-11-27T00:00:00.000Z".to_string(),
            detector_version: CONFLICT_DETECTOR_VERSION.to_string(),
        };
        let reason = conflict.reason();
        assert!(reason.contains("no default winner"), "{reason}");
        assert!(reason.contains("repo:⟨a⟩"), "{reason}");
    }
}
