//! Final-state database DDL, **SCHEMAFULL-typed**, written for a datastore
//! born on **SurrealDB 4.0** (WQ-7 greenfield: compatibility level 4 from the
//! first boot — no 3.x upgrade, no `MIGRATE EXISTING ROWS` here; every later
//! field change on a populated table must add one).
//!
//! Rules encoded here:
//! - every field any writer persists is `DEFINE FIELD IF NOT EXISTS`-declared;
//!   undeclared writes fail loudly instead of silently accepting typos;
//! - mandatory (non-`option`) only where **every** writer of the field always
//!   supplies it;
//! - domain unions (`batch_status`, `memory.kind/status/visibility`) are named
//!   with `DEFINE TYPE` — the union order is the sort order (4.0) — and the
//!   fields reference the type name; no `ASSERT $value IN [...]` remains;
//! - composite keys are **array record ids with named parts** (4.0):
//!   `source_file` is `[repo, file_path]` and `file_chunk` is
//!   `[file_id, line]`; conditions on the named parts become key-range scans
//!   and the secondary indexes that duplicated the key (`file_path`,
//!   `file_version`) are gone;
//! - semantic datetimes are `datetime`-typed; verbatim API strings stay
//!   `string`;
//! - embeddings are `array<f16>` (live-probed: DiskANN accepts the field and
//!   f32 vectors coerce on write) behind **DiskANN** indexes — the engine
//!   walks 8-bit quantised codes and reranks exactly, which absorbs B5;
//! - full-text search is a first-class channel: `FULLTEXT ANALYZER … BM25`
//!   on `memory.title`, `memory.content` and `file_chunk.content`, ranked by
//!   `search::score(1)`;
//! - every graph edge the read path crosses carries `REFERENCE` and
//!   `MATERIALIZE INTO` a `READONLY` back-reference list on each endpoint, so
//!   `recent_failures`, `why_changed`, blast radius and dead code read the
//!   list on the record instead of scanning the edge table. Edges with a
//!   union-typed endpoint cannot materialize (the engine requires the field
//!   to reference exactly one table): they keep the traversal on that side
//!   (`contains`, `authored`/`related_to`/`derived_from` out sides);
//! - tables with no writer yet (`batch_job`, `error_state`, `community`,
//!   `process`, `branch`) are declared without fields: their future lanes add
//!   their own `DEFINE FIELD` lines.
//! - E16 adds the durable `task` envelope (`task_status`, lease/fencing,
//!   checkpoint) with a UNIQUE `active_key`; terminal rows clear it to `NONE`.
//! - WQ-8 R6 makes `cancelled` a first-class `task_status` value; A5 adds the
//!   durable `cancel_requested` flag a foreign process sets on a running task
//!   (the owner observes it through its heartbeat/checkpoint). Pre-existing
//!   stores get both through `migrate::MIGRATIONS` id 2: 4.0 refuses
//!   `DEFINE TYPE OVERWRITE` while a field names the type, so the migration
//!   detaches the field (and its index) first and restores the values.
//! - WQ-9 adds memory dynamics: the `memory_tier`/surprise/momentum/decay
//!   fields on `memory` and `reasoning` (a **single** declaration of
//!   `access_count`/`last_accessed_at`), the multi-slot `memory_cluster`, the
//!   `memory_access` log and the tripartite synapse (`co_activated` + fields
//!   on `derived_from`). WQ-13 B2 supersedes the WQ-9 D5 "no session table"
//!   rule for the identity layer only: a first-class `session` row binds once
//!   on `(repo, harness, external_id)`, while the per-access buffer still
//!   keys by a string. Non-option fields added to a populated table carry
//!   `MIGRATE EXISTING ROWS` (live-probed on 4.0); **no** decay/access field
//!   lands on the AST or the structural edges.
//!
//! Everything is born fresh; statements are string literals (identifiers
//! only — no content interpolation, F-002) and may be re-run safely
//! (`IF NOT EXISTS` everywhere, LB-07).
//!
//! Materialization requires declaration order: the `READONLY` list fields are
//! defined together with their table, **before** the edge statements that
//! fill them.

use crate::error::DbError;
use crate::executor::{vars, Executor};
use crate::value::{SurrealValue, ToSql, Value, I64};

/// Node and edge table names (`internal/schema constants).
pub mod names {
    // Nodes
    pub const REPO: &str = "repo";
    pub const BRANCH: &str = "branch";
    pub const COMMIT: &str = "commit";
    pub const AUTHOR: &str = "author";
    pub const SOURCE_FILE: &str = "source_file";
    pub const FILE_CHUNK: &str = "file_chunk";
    pub const COMMIT_CHUNK: &str = "commit_chunk";
    pub const ISSUE: &str = "issue";
    pub const TRACKER: &str = "tracker";
    pub const BATCH_JOB: &str = "batch_job";
    pub const TASK: &str = "task";
    pub const PROJECT: &str = "project";
    pub const LOG_FILE: &str = "log_file";
    pub const LOG_SOURCE: &str = "log_source";
    pub const LOG_ENTRY: &str = "log_entry";
    pub const ERROR_TYPE: &str = "error_type";
    pub const ERROR_STATE: &str = "error_state";
    pub const KEY_USAGE: &str = "key_usage";
    pub const MEMORY: &str = "memory";
    pub const MEMORY_CLUSTER: &str = "memory_cluster";
    pub const MEMORY_CLUSTER_SLOT: &str = "memory_cluster_slot";
    pub const MEMORY_ACCESS: &str = "memory_access";
    pub const SESSION: &str = "session";
    pub const SCOPE: &str = "scope";
    pub const REASONING: &str = "reasoning";
    pub const WORKSTREAM: &str = "workstream";
    pub const LOG_TEMPLATE: &str = "log_template";
    pub const SYSTEM: &str = "system";
    pub const GIT_CREDENTIAL: &str = "git_credential";
    pub const LOG_PROCESSED_FILE: &str = "log_processed_file";
    pub const LOG_PENDING_NOTIFICATION: &str = "log_pending_notification";
    pub const LOG_INGEST_BATCH: &str = "log_ingest_batch";
    pub const FILE_AT_COMMIT: &str = "file_at_commit";
    pub const LLM_RESPONSE_CACHE: &str = "llm_response_cache";
    pub const SYMBOL: &str = "symbol";
    pub const COMMUNITY: &str = "community";
    pub const PROCESS: &str = "process";

    // Edges
    pub const CONTAINS: &str = "contains";
    pub const PARENT_OF: &str = "parent_of";
    pub const POINTED_TO: &str = "pointed_to";
    pub const CHANGED: &str = "changed";
    pub const AUTHORED: &str = "authored";
    pub const IMPLEMENTS: &str = "implements";
    pub const PART_OF: &str = "part_of";
    pub const HAS_REPO: &str = "has_repo";
    pub const HAS_LOG: &str = "has_log";
    pub const HAS_ENTRY: &str = "has_entry";
    pub const IS_TYPE_OF: &str = "is_type_of";
    pub const RELATED_TO: &str = "related_to";
    pub const HAS_REASONING: &str = "has_reasoning";
    pub const HAS_COMMIT_CHUNK: &str = "has_commit_chunk";
    pub const EMITS_LOG: &str = "emits_log";
    pub const SUPERSEDES: &str = "supersedes";
    pub const DERIVED_FROM: &str = "derived_from";
    pub const CO_ACTIVATED: &str = "co_activated";
    pub const PART_OF_WORKSTREAM: &str = "part_of_workstream";
    pub const CALLS: &str = "calls";
    pub const USES_TYPE: &str = "uses_type";
    pub const EXTENDS: &str = "extends";
    pub const COUPLED_WITH: &str = "coupled_with";
    pub const MEMBER_OF: &str = "member_of";
    pub const FORKED_FROM: &str = "forked_from";
}

pub use names as table_names;

/// Every DDL statement, in definition order (`schema.Definition, SCHEMAFULL
/// per). Order matters for `MATERIALIZE INTO`: the `READONLY` list field must
/// exist before the edge field that fills it.
///
/// WQ-8: this is the **template** for the executable DDL. The five DiskANN
/// statements carry the legacy 768 literals; [`generate_init_sql_with_dimension`]
/// replaces that block with statements built from the configured dimension
/// (same position, same order). Use the generator, not this list, to execute
/// DDL.
pub const INIT_STATEMENTS: &[&str] = &[
    // ── Named types (4.0): the union order is the sort order ────────────────
    "DEFINE TYPE IF NOT EXISTS batch_status AS 'pending' | 'completed' | 'failed';",
    "DEFINE TYPE IF NOT EXISTS task_status AS 'queued' | 'running' | 'completed' | 'cancelled' | 'failed';",
    "DEFINE TYPE IF NOT EXISTS memory_kind AS 'decision' | 'fix' | 'constraint' | 'rule' | 'gotcha' | 'design' | 'fact' | 'working_state' | 'observation' | 'reasoning';",
    "DEFINE TYPE IF NOT EXISTS memory_status AS 'current' | 'superseded' | 'archived' | 'stale';",
    "DEFINE TYPE IF NOT EXISTS memory_visibility AS 'team' | 'personal';",
    // WQ-13 B1: repo lifecycle (D7). Archive is reversible, delete is a
    // tombstone, purge is the only hard delete.
    "DEFINE TYPE IF NOT EXISTS repo_status AS 'active' | 'archived' | 'deleted';",
    // WQ-13 B3: scope lifecycle and the per-edge role (D3/D3a/D4). The
    // membership reuses `scope_status` so one predicate filters both rows.
    "DEFINE TYPE IF NOT EXISTS scope_kind AS 'workspace' | 'domain' | 'initiative';",
    "DEFINE TYPE IF NOT EXISTS scope_status AS 'active' | 'archived' | 'deleted';",
    "DEFINE TYPE IF NOT EXISTS member_role AS 'authority' | 'member' | 'observer';",
    // ── Full-text analyzer (lexical channel; ranked by search::score) ────────
    "DEFINE ANALYZER IF NOT EXISTS ibis_text TOKENIZERS class FILTERS lowercase, ascii;",
    // ── Node tables ──────────────────────────────────────────────────────────
    "DEFINE TABLE IF NOT EXISTS repo SCHEMAFULL;",
    // WQ-13 A3: `label` is the display field. The legacy `repo.name` column is
    // gone (greenfield reset); the startup check warns if a store still has it.
    "DEFINE FIELD IF NOT EXISTS label ON TABLE repo TYPE option<string>;",
    // WQ-13 B1: the current remote (UNIQUE while set, enforced by the
    // resolver transaction because SurrealDB has no partial unique index)
    // and the D7 lifecycle.
    "DEFINE FIELD IF NOT EXISTS remote ON TABLE repo TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE repo TYPE repo_status DEFAULT 'active' MIGRATE EXISTING ROWS AS repo_status_v1 USING 'active' FALLBACK 'active';",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE repo TYPE option<datetime>;",
    // WQ-13 B1: append-only remote history. One row per (repo, remote);
    // `remote` is UNIQUE, so a remote can never silently belong to two repos.
    // `active` marks the current remote; a re-sighting of an old remote
    // re-activates its row. `repo.remote` is the current active remote.
    "DEFINE TABLE IF NOT EXISTS repo_remote SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS repo ON TABLE repo_remote TYPE record<repo>;",
    "DEFINE FIELD IF NOT EXISTS remote ON TABLE repo_remote TYPE string;",
    "DEFINE FIELD IF NOT EXISTS first_seen ON TABLE repo_remote TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS last_seen ON TABLE repo_remote TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS active ON TABLE repo_remote TYPE bool DEFAULT true;",
    "DEFINE INDEX IF NOT EXISTS repo_remote_remote ON TABLE repo_remote COLUMNS remote UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS repo_remote_repo ON TABLE repo_remote COLUMNS repo, first_seen;",
    "DEFINE INDEX IF NOT EXISTS repo_current_remote ON TABLE repo COLUMNS remote;",
    // WQ-13 B2: first-class session identity (D2 — the session is the
    // conversation). The row binds once on `(repo, harness, external_id)`;
    // the harness external id stays on the row, while `memory.provenance.session`
    // and `memory_access.session_key` carry the internal `session:<ulid>`.
    // `start_commit` is the commit at the first capture; every capture also
    // stores its own current commit on `memory.session_commit`. `ended_at` is
    // set only by an explicit close (no harness exposes an idle/compaction
    // signal yet).
    "DEFINE TABLE IF NOT EXISTS session SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS repo ON TABLE session TYPE record<repo>;",
    "DEFINE FIELD IF NOT EXISTS external_id ON TABLE session TYPE string;",
    "DEFINE FIELD IF NOT EXISTS harness ON TABLE session TYPE string;",
    "DEFINE FIELD IF NOT EXISTS actor ON TABLE session TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS branch ON TABLE session TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS start_commit ON TABLE session TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS started_at ON TABLE session TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS ended_at ON TABLE session TYPE option<datetime>;",
    "DEFINE INDEX IF NOT EXISTS session_binding ON TABLE session COLUMNS repo, harness, external_id UNIQUE;",
    // The read path has no harness: resolve/adopt by (repo, external_id)
    // without scanning every conversation the repo ever had.
    "DEFINE INDEX IF NOT EXISTS session_external ON TABLE session COLUMNS repo, external_id;",
    "DEFINE INDEX IF NOT EXISTS session_repo_started ON TABLE session COLUMNS repo, started_at;",
    // WQ-13 B3: a scope is a first-class grouping of repos/memories (D4/D5).
    // Every repo owns exactly one `home:<repo-ulid>` workspace scope where it
    // is `authority`; team scopes are independent N:M groupings. `name` is the
    // idempotency key of the automatic home scope; the record id is an
    // assigned `scope:<ulid>`, never derived from the name.
    "DEFINE TABLE IF NOT EXISTS scope SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS name ON TABLE scope TYPE string;",
    "DEFINE FIELD IF NOT EXISTS kind ON TABLE scope TYPE scope_kind DEFAULT 'workspace';",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE scope TYPE scope_status DEFAULT 'active';",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE scope TYPE datetime DEFAULT time::now();",
    "DEFINE INDEX IF NOT EXISTS scope_name ON TABLE scope COLUMNS name UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS scope_status ON TABLE scope COLUMNS status;",
    // Materialized back-reference on repo. LEGACY (WQ-9 T5.3-R1): the
    // `has_reasoning.in` edge no longer materializes into this list; it is a
    // per-write shared-row hot spot and no code reads it. The field stays
    // declared so existing stores keep their historical values; new writes
    // leave it frozen. The per-node list
    // (`reasoning.has_reasoning_edges`) is the live materialization and stays.
    "DEFINE FIELD IF NOT EXISTS has_reasoning_edges ON TABLE repo TYPE array<record<has_reasoning>> DEFAULT [] READONLY;",
    "DEFINE TABLE IF NOT EXISTS branch SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS commit SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS hash ON TABLE commit TYPE string;",
    "DEFINE FIELD IF NOT EXISTS date ON TABLE commit TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS message ON TABLE commit TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS repo ON TABLE commit TYPE option<record<repo>>;",
    "DEFINE FIELD IF NOT EXISTS batch_status ON TABLE commit TYPE option<batch_status>;",
    "DEFINE FIELD IF NOT EXISTS batch_error ON TABLE commit TYPE option<string>;",
    // Materialized back-references on commit.
    "DEFINE FIELD IF NOT EXISTS implements_edges ON TABLE commit TYPE array<record<implements>> DEFAULT [] READONLY;",
    "DEFINE FIELD IF NOT EXISTS changed_edges ON TABLE commit TYPE array<record<changed>> DEFAULT [] READONLY;",
    "DEFINE FIELD IF NOT EXISTS has_commit_chunk_edges ON TABLE commit TYPE array<record<has_commit_chunk>> DEFAULT [] READONLY;",
    "DEFINE TABLE IF NOT EXISTS author SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS name ON TABLE author TYPE option<string>;",
    // Materialized back-references on author.
    "DEFINE FIELD IF NOT EXISTS authored_edges ON TABLE author TYPE array<record<authored>> DEFAULT [] READONLY;",
    // Composite key: one row per (repo, repo-relative path). Git ingest and
    // code ingest write the same id, so their rows unify. The named components
    // read as fields and serve key-range scans (`WHERE repo = … AND
    // file_path = …`); the secondary path indexes are gone.
    "DEFINE TABLE IF NOT EXISTS source_file SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS id ON TABLE source_file TYPE [repo: record<repo>, file_path: string];",
    "DEFINE FIELD IF NOT EXISTS path ON TABLE source_file TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS rel_path ON TABLE source_file TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS hash ON TABLE source_file TYPE option<string>;",
    // WQ-9 T2.1: stable digest of the file's structural fingerprint
    // (`ibis_db::tables::StructuralFingerprint::digest`). Additive; a file
    // without AST anchors keeps NONE.
    "DEFINE FIELD IF NOT EXISTS anchor_hash ON TABLE source_file TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS is_head ON TABLE source_file TYPE option<bool>;",
    "DEFINE FIELD IF NOT EXISTS repo_name ON TABLE source_file TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE source_file TYPE option<datetime>;",
    // Materialized back-references on source_file.
    "DEFINE FIELD IF NOT EXISTS changed_edges ON TABLE source_file TYPE array<record<changed>> DEFAULT [] READONLY;",
    // Composite key: `[file_id, line]` — the chunk location, not the file
    // version (the version lives in the `hash` field; re-ingest refreshes the
    // row in place and re-embeds it via `batch_status`). `file_id` equality
    // scans the table (engine limitation on array-valued record components:
    // only the direct key read / id range hits the key path).
    "DEFINE TABLE IF NOT EXISTS file_chunk SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS id ON TABLE file_chunk TYPE [file_id: record<source_file>, line: int];",
    "DEFINE FIELD IF NOT EXISTS file ON TABLE file_chunk TYPE option<record<source_file>>;",
    "DEFINE FIELD IF NOT EXISTS hash ON TABLE file_chunk TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS content ON TABLE file_chunk TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS symbol_name ON TABLE file_chunk TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS kind ON TABLE file_chunk TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS start_line ON TABLE file_chunk TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS end_line ON TABLE file_chunk TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS embedding ON TABLE file_chunk TYPE option<array<f16>>;",
    "DEFINE FIELD IF NOT EXISTS batch_status ON TABLE file_chunk TYPE option<batch_status>;",
    "DEFINE FIELD IF NOT EXISTS batch_id ON TABLE file_chunk TYPE option<string>;",
    // WQ-9 T0.1: temporal anchor of the file_chunk channel (`age_days` decay).
    "DEFINE FIELD IF NOT EXISTS indexed_at ON TABLE file_chunk TYPE option<datetime>;",
    "DEFINE TABLE IF NOT EXISTS commit_chunk SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS content ON TABLE commit_chunk TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS embedding ON TABLE commit_chunk TYPE option<array<f16>>;",
    "DEFINE FIELD IF NOT EXISTS batch_status ON TABLE commit_chunk TYPE option<batch_status>;",
    "DEFINE FIELD IF NOT EXISTS batch_id ON TABLE commit_chunk TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS commit_hash ON TABLE commit_chunk TYPE option<string>;",
    // Adapter-supplied verbatim string (display field; not a query key).
    "DEFINE FIELD IF NOT EXISTS commit_date ON TABLE commit_chunk TYPE option<string>;",
    // Touch stamp of the batch writer (`apply_commit_txn` sets time::now() on
    // every chunk write; F07 — undeclared writes fail loudly on SCHEMAFULL).
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE commit_chunk TYPE option<datetime>;",
    // Materialized back-reference on commit_chunk.
    "DEFINE FIELD IF NOT EXISTS has_commit_chunk_edges ON TABLE commit_chunk TYPE array<record<has_commit_chunk>> DEFAULT [] READONLY;",
    "DEFINE TABLE IF NOT EXISTS issue SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS provider ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS external_id ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS external_key ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS project_key ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS subject ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS description ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS type ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS updated_on ON TABLE issue TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS url ON TABLE issue TYPE option<string>;",
    // Materialized back-references on issue.
    "DEFINE FIELD IF NOT EXISTS implements_edges ON TABLE issue TYPE array<record<implements>> DEFAULT [] READONLY;",
    "DEFINE TABLE IF NOT EXISTS tracker SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS name ON TABLE tracker TYPE option<string>;",
    "DEFINE TABLE IF NOT EXISTS batch_job SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE batch_job TYPE option<string>;",
    // E16: durable task envelope for long passes (lease + fencing + checkpoint).
    // `active_key` is the cross-process uniqueness guard: it stays set while
    // the task is queued/running and is cleared to NONE on terminal states.
    "DEFINE TABLE IF NOT EXISTS task SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS kind ON TABLE task TYPE string;",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE task TYPE task_status DEFAULT 'queued';",
    // WQ-8 A5: cross-process cancel fence. A process that does not own the
    // live session only sets this flag; the owner's heartbeat/checkpoint
    // reads it back and aborts. Non-option field on a populated table, so the
    // legacy rows are backfilled with the default on 4.0.
    "DEFINE FIELD IF NOT EXISTS cancel_requested ON TABLE task TYPE bool DEFAULT false MIGRATE EXISTING ROWS AS task_cancel_requested_v1 USING false FALLBACK false;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE task TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS params ON TABLE task TYPE option<object> FLEXIBLE;",
    "DEFINE FIELD IF NOT EXISTS checkpoint ON TABLE task TYPE option<object> FLEXIBLE;",
    "DEFINE FIELD IF NOT EXISTS active_key ON TABLE task TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS lease_owner ON TABLE task TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS lease_epoch ON TABLE task TYPE int DEFAULT 0;",
    "DEFINE FIELD IF NOT EXISTS lease_expires_at ON TABLE task TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS claims ON TABLE task TYPE int DEFAULT 0;",
    "DEFINE FIELD IF NOT EXISTS recoveries ON TABLE task TYPE int DEFAULT 0;",
    "DEFINE FIELD IF NOT EXISTS error ON TABLE task TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS requested_by ON TABLE task TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE task TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE task TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS claimed_at ON TABLE task TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS finished_at ON TABLE task TYPE option<datetime>;",
    "DEFINE TABLE IF NOT EXISTS project SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS name ON TABLE project TYPE string;",
    "DEFINE FIELD IF NOT EXISTS baseline_commit ON TABLE project TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS baseline_branch ON TABLE project TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS baseline_source ON TABLE project TYPE option<string>;",
    // WQ-11 T2.1: `log_source = (project_key, source_id, version_ref)`.
    // Version-aware acquisition fills the version fields (T2.2/T2.3); T2.1
    // writes the identity fields only, so `MERGE` never clears them.
    "DEFINE TABLE IF NOT EXISTS log_source SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE log_source TYPE option<record<project>>;",
    "DEFINE FIELD IF NOT EXISTS project_key ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS source_id ON TABLE log_source TYPE string;",
    "DEFINE FIELD IF NOT EXISTS version_ref ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS version_source ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS confidence ON TABLE log_source TYPE option<float>;",
    "DEFINE FIELD IF NOT EXISTS resolved_commit ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS branch ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS env ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS host ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS warnings ON TABLE log_source TYPE option<array<string>>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE log_source TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE log_source TYPE datetime DEFAULT time::now();",
    // WQ-11 T2.4: review/monitor state. Nullable on legacy rows; the API
    // derives auto/review/stale from confidence/version/commit and stores only
    // explicit human decisions here.
    "DEFINE FIELD IF NOT EXISTS last_seen_at ON TABLE log_source TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS review_state ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS review_note ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS confirmed_by ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS confirmed_at ON TABLE log_source TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS muted ON TABLE log_source TYPE option<bool> DEFAULT false;",
    "DEFINE FIELD IF NOT EXISTS muted_by ON TABLE log_source TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS muted_at ON TABLE log_source TYPE option<datetime>;",
    "DEFINE TABLE IF NOT EXISTS log_file SCHEMAFULL;",
    // path stays optional: the cost tracker may UPSERT a tokens_used row before
    // the analyzer's first MERGE R1; the index below is a lookup, not a key
    // (WQ-11 T2.1: legacy basename rows coexist with the new identity).
    "DEFINE FIELD IF NOT EXISTS path ON TABLE log_file TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE log_file TYPE option<record<project>>;",
    "DEFINE FIELD IF NOT EXISTS log_source ON TABLE log_file TYPE option<record<log_source>>;",
    "DEFINE FIELD IF NOT EXISTS file_name ON TABLE log_file TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS version_ref ON TABLE log_file TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS last_seen_at ON TABLE log_file TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS offset ON TABLE log_file TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS tokens_used ON TABLE log_file TYPE option<int>;",
    "DEFINE TABLE IF NOT EXISTS log_entry SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE log_entry TYPE option<datetime>;",
    // Materialized back-references on log_entry.
    "DEFINE FIELD IF NOT EXISTS is_type_of_edges ON TABLE log_entry TYPE array<record<is_type_of>> DEFAULT [] READONLY;",
    "DEFINE TABLE IF NOT EXISTS error_type SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS hash ON TABLE error_type TYPE string;",
    "DEFINE FIELD IF NOT EXISTS category ON TABLE error_type TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS stack_trace ON TABLE error_type TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS severity ON TABLE error_type TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS template ON TABLE error_type TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE error_type TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS hidden ON TABLE error_type TYPE option<bool>;",
    "DEFINE FIELD IF NOT EXISTS embedding ON TABLE error_type TYPE option<array<f16>>;",
    // Materialized back-references on error_type.
    "DEFINE FIELD IF NOT EXISTS is_type_of_edges ON TABLE error_type TYPE array<record<is_type_of>> DEFAULT [] READONLY;",
    "DEFINE FIELD IF NOT EXISTS related_to_edges ON TABLE error_type TYPE array<record<related_to>> DEFAULT [] READONLY;",
    "DEFINE TABLE IF NOT EXISTS error_state SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS key_usage SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS requests ON TABLE key_usage TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS owner ON TABLE key_usage TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS date ON TABLE key_usage TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS last_updated ON TABLE key_usage TYPE option<datetime>;",
    "DEFINE TABLE IF NOT EXISTS memory SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS kind ON TABLE memory TYPE memory_kind DEFAULT 'fact';",
    "DEFINE FIELD IF NOT EXISTS title ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS content ON TABLE memory TYPE string;",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE memory TYPE memory_status DEFAULT 'current';",
    "DEFINE FIELD IF NOT EXISTS confidence ON TABLE memory TYPE option<float> DEFAULT 0.7;",
    "DEFINE FIELD IF NOT EXISTS visibility ON TABLE memory TYPE memory_visibility DEFAULT 'team';",
    "DEFINE FIELD IF NOT EXISTS owner ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS tags ON TABLE memory TYPE option<array<string>> DEFAULT [];",
    // C7: per-kind structured attributes. FLEXIBLE = nested free-form inside
    // the object; the rest of the table stays SCHEMAFULL.
    "DEFINE FIELD IF NOT EXISTS details ON TABLE memory TYPE option<object> FLEXIBLE;",
    "DEFINE FIELD IF NOT EXISTS branch ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE memory TYPE option<record<repo>>;",
    "DEFINE FIELD IF NOT EXISTS valid_from ON TABLE memory TYPE option<datetime> DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS valid_until ON TABLE memory TYPE option<datetime>;",
    // provenance members are declared (option<…>); the object itself tolerates
    // partial writer shapes — free-form members land through the declared subfields.
    "DEFINE FIELD IF NOT EXISTS provenance ON TABLE memory TYPE option<object>;",
    "DEFINE FIELD IF NOT EXISTS provenance.agent ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS provenance.session ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS provenance.tool ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS provenance.imported_from ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS provenance.source_hash ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS provenance.source_path ON TABLE memory TYPE option<string>;",
    // Layer 3 git-bound claims: denormalized scalars for ancestry indexing + record
    // links for audit; dirty/orphan bookkeeping.
    "DEFINE FIELD IF NOT EXISTS introduced_in_oid ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS invalidated_at_oid ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS provenance.introduced_in_commit ON TABLE memory TYPE option<record<commit>>;",
    "DEFINE FIELD IF NOT EXISTS provenance.invalidated_at_commit ON TABLE memory TYPE option<record<commit>>;",
    "DEFINE FIELD IF NOT EXISTS provenance.dirty ON TABLE memory TYPE option<bool>;",
    "DEFINE FIELD IF NOT EXISTS provenance.worktree_hash ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS provenance.promote_on_commit ON TABLE memory TYPE option<bool>;",
    "DEFINE FIELD IF NOT EXISTS provenance.orphan_oid ON TABLE memory TYPE option<string>;",
    // Claim store: SoT marker (git = derived from .ibis/claims/, tree is truth) + policy audit field.
    "DEFINE FIELD IF NOT EXISTS store ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS policy_applied ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS embedding ON TABLE memory TYPE option<array<f16>>;",
    // WQ-9 T1.1: memory dynamics (D7 — `memory_tier` is a plain string, the
    // Rust enum parses with a `medium` fallback). This is the **only**
    // declaration of `access_count`/`last_accessed_at`; the AST and the
    // structural edges never carry decay/access fields. Every non-option field
    // added to a populated table carries `MIGRATE EXISTING ROWS` (live-probed
    // on 4.0: the migration rewrites legacy rows and never clobbers a later
    // writer update).
    "DEFINE FIELD IF NOT EXISTS memory_tier ON TABLE memory TYPE string DEFAULT 'medium' MIGRATE EXISTING ROWS AS memory_tier_v1 USING 'medium' FALLBACK 'medium';",
    "DEFINE FIELD IF NOT EXISTS surprise_score ON TABLE memory TYPE option<float>;",
    "DEFINE FIELD IF NOT EXISTS residual_surprise ON TABLE memory TYPE float DEFAULT 1.0 MIGRATE EXISTING ROWS AS memory_residual_v1 USING 1.0 FALLBACK 1.0;",
    "DEFINE FIELD IF NOT EXISTS momentum_acc ON TABLE memory TYPE float DEFAULT 0.0 MIGRATE EXISTING ROWS AS memory_momentum_v1 USING 0.0 FALLBACK 0.0;",
    "DEFINE FIELD IF NOT EXISTS relevance_weight ON TABLE memory TYPE float DEFAULT 1.0 MIGRATE EXISTING ROWS AS memory_relevance_v1 USING 1.0 FALLBACK 1.0;",
    "DEFINE FIELD IF NOT EXISTS decay_rate ON TABLE memory TYPE float DEFAULT 0.02 MIGRATE EXISTING ROWS AS memory_decay_v1 USING 0.02 FALLBACK 0.02;",
    "DEFINE FIELD IF NOT EXISTS last_accessed_at ON TABLE memory TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS access_count ON TABLE memory TYPE int DEFAULT 0 MIGRATE EXISTING ROWS AS memory_access_v1 USING 0 FALLBACK 0;",
    "DEFINE FIELD IF NOT EXISTS pinned ON TABLE memory TYPE bool DEFAULT false MIGRATE EXISTING ROWS AS memory_pinned_v1 USING false FALLBACK false;",
    "DEFINE FIELD IF NOT EXISTS last_decay_at ON TABLE memory TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS promotion_score ON TABLE memory TYPE option<float>;",
    // valid | changed | deleted | unknown
    "DEFINE FIELD IF NOT EXISTS structural_state ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS anchor_hash ON TABLE memory TYPE option<string>;",
    // WQ-9 T4.2: optional turn identity captured with an observation (kept
    // out of `details` so strict schema enforcement never rejects it).
    "DEFINE FIELD IF NOT EXISTS turn_id ON TABLE memory TYPE option<string>;",
    // WQ-13 B2: the current commit at capture time (per-capture attribution).
    // A dedicated field for the same reason as `turn_id`: the observation
    // details contract keeps the C8 invariants, so a plain capture cannot
    // carry an extra `details.session_commit` without failing strict mode.
    "DEFINE FIELD IF NOT EXISTS session_commit ON TABLE memory TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS surprise_updated_at ON TABLE memory TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE memory TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE memory TYPE datetime DEFAULT time::now();",
    // Materialized back-references on memory.
    "DEFINE FIELD IF NOT EXISTS supersedes_edges ON TABLE memory TYPE array<record<supersedes>> DEFAULT [] READONLY;",
    "DEFINE FIELD IF NOT EXISTS superseded_by_edges ON TABLE memory TYPE array<record<supersedes>> DEFAULT [] READONLY;",
    "DEFINE FIELD IF NOT EXISTS derived_from_edges ON TABLE memory TYPE array<record<derived_from>> DEFAULT [] READONLY;",
    "DEFINE TABLE IF NOT EXISTS reasoning SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS question ON TABLE reasoning TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS outcome ON TABLE reasoning TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS embedding ON TABLE reasoning TYPE option<array<f16>>;",
    // WQ-9 T0.1: reasoning timestamps (dynamics bookkeeping; optional so the
    // legacy writer keeps working without a migration).
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE reasoning TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE reasoning TYPE option<datetime>;",
    // WQ-9 T1.1: reasoning dynamics (same single-source contract as `memory`).
    "DEFINE FIELD IF NOT EXISTS memory_tier ON TABLE reasoning TYPE string DEFAULT 'medium' MIGRATE EXISTING ROWS AS reasoning_tier_v1 USING 'medium' FALLBACK 'medium';",
    "DEFINE FIELD IF NOT EXISTS surprise_score ON TABLE reasoning TYPE option<float>;",
    "DEFINE FIELD IF NOT EXISTS momentum_acc ON TABLE reasoning TYPE float DEFAULT 0.0 MIGRATE EXISTING ROWS AS reasoning_momentum_v1 USING 0.0 FALLBACK 0.0;",
    "DEFINE FIELD IF NOT EXISTS relevance_weight ON TABLE reasoning TYPE float DEFAULT 1.0 MIGRATE EXISTING ROWS AS reasoning_relevance_v1 USING 1.0 FALLBACK 1.0;",
    "DEFINE FIELD IF NOT EXISTS decay_rate ON TABLE reasoning TYPE float DEFAULT 0.02 MIGRATE EXISTING ROWS AS reasoning_decay_v1 USING 0.02 FALLBACK 0.02;",
    "DEFINE FIELD IF NOT EXISTS last_accessed_at ON TABLE reasoning TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS access_count ON TABLE reasoning TYPE int DEFAULT 0 MIGRATE EXISTING ROWS AS reasoning_access_v1 USING 0 FALLBACK 0;",
    "DEFINE FIELD IF NOT EXISTS pinned ON TABLE reasoning TYPE bool DEFAULT false MIGRATE EXISTING ROWS AS reasoning_pinned_v1 USING false FALLBACK false;",
    "DEFINE FIELD IF NOT EXISTS last_decay_at ON TABLE reasoning TYPE option<datetime>;",
    // Materialized back-references on reasoning.
    "DEFINE FIELD IF NOT EXISTS has_reasoning_edges ON TABLE reasoning TYPE array<record<has_reasoning>> DEFAULT [] READONLY;",
    // ── WQ-9 memory dynamics ────────────────────────────────────────────────
    // `memory_cluster` holds the multi-slot associative fast weights. `slots`
    // is a **flat** `K × dim` f16 array (the 4.0 type system does not guarantee
    // `array<array<f16>>`); `slot_weights` is K long and `momentum_vec` is
    // `dim` long — `dim` is the effective boot dimension (WQ-8), never the
    // 768 constant. The record id is `memory_cluster:<sha256(key)[..16]>`.
    "DEFINE TABLE IF NOT EXISTS memory_cluster SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE memory_cluster TYPE record<repo>;",
    // team | personal:<owner>
    "DEFINE FIELD IF NOT EXISTS scope ON TABLE memory_cluster TYPE string;",
    // memory|file|symbol|issue|session_key|project
    "DEFINE FIELD IF NOT EXISTS anchor_kind ON TABLE memory_cluster TYPE string;",
    "DEFINE FIELD IF NOT EXISTS anchor_key ON TABLE memory_cluster TYPE string;",
    "DEFINE FIELD IF NOT EXISTS slots ON TABLE memory_cluster TYPE option<array<f16>>;",
    "DEFINE FIELD IF NOT EXISTS slot_weights ON TABLE memory_cluster TYPE option<array<float>>;",
    "DEFINE FIELD IF NOT EXISTS momentum_vec ON TABLE memory_cluster TYPE option<array<f16>>;",
    "DEFINE FIELD IF NOT EXISTS momentum_acc ON TABLE memory_cluster TYPE float DEFAULT 0.0 MIGRATE EXISTING ROWS AS cluster_momentum_v1 USING 0.0 FALLBACK 0.0;",
    "DEFINE FIELD IF NOT EXISTS member_count ON TABLE memory_cluster TYPE int DEFAULT 0 MIGRATE EXISTING ROWS AS cluster_members_v1 USING 0 FALLBACK 0;",
    "DEFINE FIELD IF NOT EXISTS surprise_mean ON TABLE memory_cluster TYPE float DEFAULT 0.0 MIGRATE EXISTING ROWS AS cluster_mean_v1 USING 0.0 FALLBACK 0.0;",
    "DEFINE FIELD IF NOT EXISTS surprise_m2 ON TABLE memory_cluster TYPE float DEFAULT 0.0 MIGRATE EXISTING ROWS AS cluster_m2_v1 USING 0.0 FALLBACK 0.0;",
    "DEFINE FIELD IF NOT EXISTS last_event_at ON TABLE memory_cluster TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS last_reflection_at ON TABLE memory_cluster TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS reflection_cooldown_secs ON TABLE memory_cluster TYPE int DEFAULT 600 MIGRATE EXISTING ROWS AS cluster_cooldown_v1 USING 600 FALLBACK 600;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE memory_cluster TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE memory_cluster TYPE datetime DEFAULT time::now();",
    // WQ-9 T3.3: the per-slot fallback named by §2.3.2. A 768-value row is
    // ~5 ms to rewrite instead of ~600 ms for the flat K×dim array; the
    // cluster row keeps the bookkeeping (`slots = NONE` after the first
    // per-slot write) and `momentum_vec` (dim values).
    "DEFINE TABLE IF NOT EXISTS memory_cluster_slot SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS cluster ON TABLE memory_cluster_slot TYPE record<memory_cluster>;",
    "DEFINE FIELD IF NOT EXISTS slot_index ON TABLE memory_cluster_slot TYPE int;",
    "DEFINE FIELD IF NOT EXISTS slot ON TABLE memory_cluster_slot TYPE option<array<f16>>;",
    "DEFINE FIELD IF NOT EXISTS weight ON TABLE memory_cluster_slot TYPE float DEFAULT 0.0;",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE memory_cluster_slot TYPE datetime DEFAULT time::now();",
    "DEFINE INDEX IF NOT EXISTS memory_cluster_slot_index ON TABLE memory_cluster_slot COLUMNS cluster, slot_index UNIQUE;",
    // `memory_access` is the access log. WQ-13 B2: the optional
    // `session_key` references the first-class `session` row
    // (`session:<ulid>`); `distinct_sessions` is counted in Rust over
    // `SELECT memory, session_key` rows.
    "DEFINE TABLE IF NOT EXISTS memory_access SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS memory ON TABLE memory_access TYPE record<memory>;",
    "DEFINE FIELD IF NOT EXISTS session_key ON TABLE memory_access TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS actor ON TABLE memory_access TYPE option<string>;",
    // vector|lexical|context|expand|manual
    "DEFINE FIELD IF NOT EXISTS channel ON TABLE memory_access TYPE string;",
    "DEFINE FIELD IF NOT EXISTS query_hash ON TABLE memory_access TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS score ON TABLE memory_access TYPE option<float>;",
    "DEFINE FIELD IF NOT EXISTS accessed_at ON TABLE memory_access TYPE datetime DEFAULT time::now();",
    "DEFINE TABLE IF NOT EXISTS log_template SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS format_string ON TABLE log_template TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS regex ON TABLE log_template TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS source_file ON TABLE log_template TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS source_line ON TABLE log_template TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS origin ON TABLE log_template TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS category ON TABLE log_template TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE log_template TYPE option<datetime>;",
    "DEFINE TABLE IF NOT EXISTS file_at_commit SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS oid ON TABLE file_at_commit TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS path ON TABLE file_at_commit TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS hash ON TABLE file_at_commit TYPE option<string>;",
    // Byte-exact code content (PR #35 hot cache); F-002: bound, never escaped.
    "DEFINE FIELD IF NOT EXISTS content ON TABLE file_at_commit TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE file_at_commit TYPE option<datetime>;",
    "DEFINE TABLE IF NOT EXISTS system SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS tokens_used ON TABLE system TYPE option<int>;",
    // WQ-9 T3.5/T4.1: maintenance cadence markers for the daily decay sweep
    // and the weekly invariance-promotion pass (one row, `system:maintenance`).
    "DEFINE FIELD IF NOT EXISTS decay_sweep_last_run_at ON TABLE system TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS promotion_last_run_at ON TABLE system TYPE option<datetime>;",
    // WQ-8: authoritative embedding dimension of this store. The singleton
    // record `system:embedding` is written by `store_dimension` /
    // `init_schema_with_dimension`; the DiskANN indexes below are fixed at
    // first boot and a later boot with another dimension is rejected.
    "DEFINE FIELD IF NOT EXISTS embedding_dimension ON TABLE system TYPE option<int>;",
    // WQ-14 T1.3: product health singleton cadence markers and per-rule state.
    "DEFINE FIELD IF NOT EXISTS last_light_at ON TABLE system TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS last_full_at ON TABLE system TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS last_rollup_at ON TABLE system TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS health_state ON TABLE system TYPE option<object> FLEXIBLE;",
    // WQ-14 T1.3: content-free snapshots and metric series (additive tables).
    "DEFINE TYPE IF NOT EXISTS health_severity AS 'info' | 'warn' | 'error';",
    "DEFINE TYPE IF NOT EXISTS health_advice_status AS 'open' | 'acknowledged' | 'applied' | 'dismissed' | 'expired';",
    "DEFINE TABLE IF NOT EXISTS health_snapshot SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS schema_version ON TABLE health_snapshot TYPE int DEFAULT 1;",
    "DEFINE FIELD IF NOT EXISTS generated_at ON TABLE health_snapshot TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS scope ON TABLE health_snapshot TYPE string;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE health_snapshot TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE health_snapshot TYPE string;",
    "DEFINE FIELD IF NOT EXISTS version ON TABLE health_snapshot TYPE string;",
    "DEFINE FIELD IF NOT EXISTS role ON TABLE health_snapshot TYPE string;",
    "DEFINE FIELD IF NOT EXISTS uptime_secs ON TABLE health_snapshot TYPE int;",
    "DEFINE FIELD IF NOT EXISTS payload ON TABLE health_snapshot TYPE object FLEXIBLE;",
    "DEFINE FIELD IF NOT EXISTS warnings ON TABLE health_snapshot TYPE array<string> DEFAULT [];",
    "DEFINE INDEX IF NOT EXISTS health_snapshot_scope ON TABLE health_snapshot COLUMNS scope, project, generated_at;",
    "DEFINE TABLE IF NOT EXISTS metric_sample SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS name ON TABLE metric_sample TYPE string;",
    "DEFINE FIELD IF NOT EXISTS value ON TABLE metric_sample TYPE float;",
    "DEFINE FIELD IF NOT EXISTS unit ON TABLE metric_sample TYPE string;",
    "DEFINE FIELD IF NOT EXISTS scope ON TABLE metric_sample TYPE string;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE metric_sample TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS labels ON TABLE metric_sample TYPE option<object> FLEXIBLE;",
    "DEFINE FIELD IF NOT EXISTS sampled_at ON TABLE metric_sample TYPE datetime DEFAULT time::now();",
    "DEFINE INDEX IF NOT EXISTS metric_sample_name_time ON TABLE metric_sample COLUMNS name, sampled_at;",
    "DEFINE INDEX IF NOT EXISTS metric_sample_scope_time ON TABLE metric_sample COLUMNS scope, project, sampled_at;",
    "DEFINE TABLE IF NOT EXISTS health_advice SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS rule ON TABLE health_advice TYPE string;",
    "DEFINE FIELD IF NOT EXISTS severity ON TABLE health_advice TYPE health_severity;",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE health_advice TYPE health_advice_status DEFAULT 'open';",
    "DEFINE FIELD IF NOT EXISTS scope ON TABLE health_advice TYPE string;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE health_advice TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS dedupe_key ON TABLE health_advice TYPE string;",
    "DEFINE FIELD IF NOT EXISTS evidence ON TABLE health_advice TYPE object FLEXIBLE;",
    "DEFINE FIELD IF NOT EXISTS message ON TABLE health_advice TYPE string;",
    "DEFINE FIELD IF NOT EXISTS action ON TABLE health_advice TYPE option<object> FLEXIBLE;",
    "DEFINE FIELD IF NOT EXISTS outcome ON TABLE health_advice TYPE option<object> FLEXIBLE;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE health_advice TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE health_advice TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS applied_at ON TABLE health_advice TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS expires_at ON TABLE health_advice TYPE option<datetime>;",
    // WQ-14 T2.2: optional explicit-user audit note (never collector-generated).
    "DEFINE FIELD IF NOT EXISTS note ON TABLE health_advice TYPE option<string>;",
    "DEFINE INDEX IF NOT EXISTS health_advice_status ON TABLE health_advice COLUMNS status, severity, created_at;",
    "DEFINE INDEX IF NOT EXISTS health_advice_rule ON TABLE health_advice COLUMNS rule, created_at;",
    "DEFINE INDEX IF NOT EXISTS health_advice_dedupe ON TABLE health_advice COLUMNS dedupe_key UNIQUE;",
    "DEFINE TABLE IF NOT EXISTS git_credential SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS target ON TABLE git_credential TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS provider ON TABLE git_credential TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS auth_type ON TABLE git_credential TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS token ON TABLE git_credential TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS username ON TABLE git_credential TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS ssh_private_key ON TABLE git_credential TYPE option<string>;",
    "DEFINE TABLE IF NOT EXISTS log_processed_file SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS path ON TABLE log_processed_file TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS hash ON TABLE log_processed_file TYPE string;",
    "DEFINE FIELD IF NOT EXISTS processed_at ON TABLE log_processed_file TYPE option<datetime>;",
    "DEFINE TABLE IF NOT EXISTS log_pending_notification SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE log_pending_notification TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS log_file ON TABLE log_pending_notification TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS errors_count ON TABLE log_pending_notification TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS severity ON TABLE log_pending_notification TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS content ON TABLE log_pending_notification TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE log_pending_notification TYPE option<datetime>;",
    // WQ-11 T1.4: notification claim/lease. A reader claims a bounded batch
    // before sending and clears/expires the claim after; a second client sees
    // no unclaimed rows instead of sending a duplicate digest.
    "DEFINE FIELD IF NOT EXISTS claimed_by ON TABLE log_pending_notification TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS claim_expires_at ON TABLE log_pending_notification TYPE option<datetime>;",
    // WQ-11 T1.4: idempotency ledger for the async ingest endpoints. One row
    // per `Idempotency-Key`/batch_id, with a TTL (`expires_at`); the unique
    // index makes the first writer win and a replay read the stored response.
    "DEFINE TABLE IF NOT EXISTS log_ingest_batch SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS batch_id ON TABLE log_ingest_batch TYPE string;",
    "DEFINE FIELD IF NOT EXISTS project ON TABLE log_ingest_batch TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS source ON TABLE log_ingest_batch TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS accepted ON TABLE log_ingest_batch TYPE int DEFAULT 0;",
    "DEFINE FIELD IF NOT EXISTS dropped ON TABLE log_ingest_batch TYPE int DEFAULT 0;",
    // pending (in flight) | accepted (202 stored) | failed (retry allowed)
    "DEFINE FIELD IF NOT EXISTS status ON TABLE log_ingest_batch TYPE string DEFAULT 'pending';",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE log_ingest_batch TYPE datetime DEFAULT time::now();",
    "DEFINE FIELD IF NOT EXISTS expires_at ON TABLE log_ingest_batch TYPE option<datetime>;",
    // B6: persistent (L2) embedding cache — exact-key lookups only (no ANN):
    // the key is `{model}:{dim}:{sha256(text)}` and `dim` mirrors the
    // DiskANN DIMENSION below (EMBEDDING_DIMENSION).
    "DEFINE TABLE IF NOT EXISTS embedding_cache SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS key ON TABLE embedding_cache TYPE string;",
    "DEFINE FIELD IF NOT EXISTS model ON TABLE embedding_cache TYPE string;",
    "DEFINE FIELD IF NOT EXISTS dim ON TABLE embedding_cache TYPE int;",
    "DEFINE FIELD IF NOT EXISTS embedding ON TABLE embedding_cache TYPE array<float>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE embedding_cache TYPE option<datetime>;",
    // D12: exact-match LLM response cache (opt-in, best-effort). The key is
    // `{call_site}:{model}:{sha256(context, full_prompt)}`; the record id is
    // the SHA-256 of that key (deterministic, idempotent UPSERT).
    "DEFINE TABLE IF NOT EXISTS llm_response_cache SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS key ON TABLE llm_response_cache TYPE string;",
    "DEFINE FIELD IF NOT EXISTS response ON TABLE llm_response_cache TYPE string;",
    "DEFINE FIELD IF NOT EXISTS finish_reason ON TABLE llm_response_cache TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE llm_response_cache TYPE option<datetime>;",
    // Axon-like tables (no writer yet — future lanes declare their fields).
    "DEFINE TABLE IF NOT EXISTS symbol SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS name ON TABLE symbol TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS file ON TABLE symbol TYPE option<record<source_file>>;",
    // WQ-9 T0.1: the AST writer already sets `kind`; `last_seen_at` is the
    // sighting stamp for the future age-based orphan sweep. The T0.1 prune is
    // file-removal only (per the worker prompt), so no N-day reader lands here.
    "DEFINE FIELD IF NOT EXISTS kind ON TABLE symbol TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS last_seen_at ON TABLE symbol TYPE option<datetime>;",
    // Materialized back-references on symbol (blast radius + dead code read these).
    "DEFINE FIELD IF NOT EXISTS calls_made_edges ON TABLE symbol TYPE array<record<calls>> DEFAULT [] READONLY;",
    "DEFINE FIELD IF NOT EXISTS calls_received_edges ON TABLE symbol TYPE array<record<calls>> DEFAULT [] READONLY;",
    "DEFINE TABLE IF NOT EXISTS community SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS process SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS workstream SCHEMAFULL;",
    // F4 §A.3 workstream browse: the lane declares its fields (the table
    // shipped empty as an Axon-like placeholder). Additive, idempotent.
    "DEFINE FIELD IF NOT EXISTS name ON TABLE workstream TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS status ON TABLE workstream TYPE option<string>;",
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE workstream TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS updated_at ON TABLE workstream TYPE option<datetime>;",
    // ── Edge tables (written only via RELATE; extra writer fields declared) ──
    // `contains` keeps plain in/out: both endpoints are union-typed and the
    // engine refuses MATERIALIZE INTO for a field that references more than
    // one table (live probe). C7 may split the edge later.
    "DEFINE TABLE IF NOT EXISTS contains TYPE RELATION SCHEMAFULL;",
    // in may be repo (repo→branch/file) or source_file (file→symbol); out stays branch|source_file|symbol.
    "REMOVE FIELD IF EXISTS in ON TABLE contains;",
    "REMOVE FIELD IF EXISTS out ON TABLE contains;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE contains TYPE record<repo | source_file>;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE contains TYPE record<branch | source_file | symbol>;",
    "DEFINE TABLE IF NOT EXISTS parent_of TYPE RELATION IN commit OUT commit SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS pointed_to TYPE RELATION IN branch OUT commit SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS changed TYPE RELATION IN commit OUT source_file SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS impact ON TABLE changed TYPE option<float>;",
    "DEFINE FIELD IF NOT EXISTS added ON TABLE changed TYPE option<int>;",
    "DEFINE FIELD IF NOT EXISTS deleted ON TABLE changed TYPE option<int>;",
    // WQ-9 T0.1: the reasoning-outcome reinforcement updates this edge
    // (`save_reasoning_outcome`); undeclared writes fail SCHEMAFULL.
    "DEFINE FIELD IF NOT EXISTS usage_weight ON TABLE changed TYPE option<float>;",
    // Materialized: both endpoints single-typed.
    "REMOVE FIELD IF EXISTS in ON TABLE changed;",
    "REMOVE FIELD IF EXISTS out ON TABLE changed;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE changed TYPE record<commit> REFERENCE MATERIALIZE INTO commit.changed_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE changed TYPE record<source_file> REFERENCE MATERIALIZE INTO source_file.changed_edges;",
    // `authored` materializes the author side only (out is a union).
    "DEFINE TABLE IF NOT EXISTS authored TYPE RELATION SCHEMAFULL;",
    "REMOVE FIELD IF EXISTS in ON TABLE authored;",
    "REMOVE FIELD IF EXISTS out ON TABLE authored;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE authored TYPE record<author> REFERENCE MATERIALIZE INTO author.authored_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE authored TYPE record<commit | issue>;",
    "DEFINE TABLE IF NOT EXISTS implements TYPE RELATION IN commit OUT issue SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS confidence ON TABLE implements TYPE option<float>;",
    "DEFINE FIELD IF NOT EXISTS usage_weight ON TABLE implements TYPE option<float>;",
    "REMOVE FIELD IF EXISTS in ON TABLE implements;",
    "REMOVE FIELD IF EXISTS out ON TABLE implements;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE implements TYPE record<commit> REFERENCE MATERIALIZE INTO commit.implements_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE implements TYPE record<issue> REFERENCE MATERIALIZE INTO issue.implements_edges;",
    "DEFINE TABLE IF NOT EXISTS part_of TYPE RELATION IN issue OUT tracker SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS has_repo TYPE RELATION IN project OUT repo SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS has_log TYPE RELATION IN project OUT log_file SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS has_entry TYPE RELATION IN log_file OUT log_entry SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS is_type_of TYPE RELATION IN log_entry OUT error_type SCHEMAFULL;",
    "REMOVE FIELD IF EXISTS in ON TABLE is_type_of;",
    "REMOVE FIELD IF EXISTS out ON TABLE is_type_of;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE is_type_of TYPE record<log_entry> REFERENCE MATERIALIZE INTO log_entry.is_type_of_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE is_type_of TYPE record<error_type> REFERENCE MATERIALIZE INTO error_type.is_type_of_edges;",
    // `related_to` materializes the error_type side only (out is a union).
    "DEFINE TABLE IF NOT EXISTS related_to TYPE RELATION SCHEMAFULL;",
    "REMOVE FIELD IF EXISTS in ON TABLE related_to;",
    "REMOVE FIELD IF EXISTS out ON TABLE related_to;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE related_to TYPE record<error_type> REFERENCE MATERIALIZE INTO error_type.related_to_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE related_to TYPE record<source_file | file_chunk | issue>;",
    // WQ-13 B6.1: the `has_memory` edge table is gone. Ownership is the
    // scalar `memory.project`; sharing is `member_of`. The legacy table and
    // its materializations are detected by the startup check (reset required).
    "DEFINE TABLE IF NOT EXISTS has_reasoning TYPE RELATION IN repo OUT reasoning SCHEMAFULL;",
    "REMOVE FIELD IF EXISTS in ON TABLE has_reasoning;",
    "REMOVE FIELD IF EXISTS out ON TABLE has_reasoning;",
    // No repo-side materialization (the reasoning writer shares the memory
    // write path); the per-reasoning list stays.
    "DEFINE FIELD IF NOT EXISTS in ON TABLE has_reasoning TYPE record<repo>;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE has_reasoning TYPE record<reasoning> REFERENCE MATERIALIZE INTO reasoning.has_reasoning_edges;",
    "DEFINE TABLE IF NOT EXISTS has_commit_chunk TYPE RELATION IN commit OUT commit_chunk SCHEMAFULL;",
    "REMOVE FIELD IF EXISTS in ON TABLE has_commit_chunk;",
    "REMOVE FIELD IF EXISTS out ON TABLE has_commit_chunk;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE has_commit_chunk TYPE record<commit> REFERENCE MATERIALIZE INTO commit.has_commit_chunk_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE has_commit_chunk TYPE record<commit_chunk> REFERENCE MATERIALIZE INTO commit_chunk.has_commit_chunk_edges;",
    "DEFINE TABLE IF NOT EXISTS emits_log TYPE RELATION IN source_file OUT log_template SCHEMAFULL;",
    // Axon-like edges
    "DEFINE TABLE IF NOT EXISTS calls TYPE RELATION IN symbol OUT symbol SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS file ON TABLE calls TYPE option<record<source_file>>;",
    "DEFINE FIELD IF NOT EXISTS line ON TABLE calls TYPE option<int>;",
    "REMOVE FIELD IF EXISTS in ON TABLE calls;",
    "REMOVE FIELD IF EXISTS out ON TABLE calls;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE calls TYPE record<symbol> REFERENCE MATERIALIZE INTO symbol.calls_made_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE calls TYPE record<symbol> REFERENCE MATERIALIZE INTO symbol.calls_received_edges;",
    "DEFINE TABLE IF NOT EXISTS uses_type TYPE RELATION IN symbol OUT symbol SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS extends TYPE RELATION IN symbol OUT symbol SCHEMAFULL;",
    "DEFINE TABLE IF NOT EXISTS coupled_with TYPE RELATION IN source_file OUT source_file SCHEMAFULL;",
    "DEFINE FIELD IF NOT EXISTS commit ON TABLE coupled_with TYPE option<record<commit>>;",
    // WQ-13 B3: repurpose the unused legacy `symbol→community` membership
    // (no writer ever existed) into the scope graph. OVERWRITE — not
    // IF NOT EXISTS — replaces the old endpoint types on a store that already
    // ran the previous DDL; on SurrealDB 4.0 it keeps existing rows, extra
    // fields and indexes, so a re-run is idempotent. The `symbol`/`community`
    // placeholder tables stay untouched.
    "DEFINE TABLE OVERWRITE member_of TYPE RELATION IN repo | memory OUT scope SCHEMAFULL;",
    // Per-edge role (D3a): the same repo can be `authority` in its home scope
    // and `member` elsewhere; a memory edge is a `member` by default. The
    // non-option fields carry `MIGRATE EXISTING ROWS` because `OVERWRITE` may
    // preserve legacy rows on a pre-B3 store (4.0 refuses a non-option field
    // on a populated table without it).
    "DEFINE FIELD IF NOT EXISTS role ON TABLE member_of TYPE member_role DEFAULT 'member' MIGRATE EXISTING ROWS AS member_of_role_v1 USING 'member' FALLBACK 'member';",
    // Membership lifecycle shares the scope vocabulary: B4 filters
    // `member_of.status = 'active'` (or `!= 'deleted'` with include_archived).
    "DEFINE FIELD IF NOT EXISTS status ON TABLE member_of TYPE scope_status DEFAULT 'active' MIGRATE EXISTING ROWS AS member_of_status_v1 USING 'active' FALLBACK 'active';",
    // Optional: a legacy row may predate the timestamp, and 4.0 requires a
    // constant FALLBACK for a datetime migration. New edges get `time::now()`.
    "DEFINE FIELD IF NOT EXISTS created_at ON TABLE member_of TYPE option<datetime> DEFAULT time::now();",
    "DEFINE INDEX IF NOT EXISTS member_of_in ON TABLE member_of COLUMNS in;",
    "DEFINE INDEX IF NOT EXISTS member_of_out ON TABLE member_of COLUMNS out;",
    "DEFINE INDEX IF NOT EXISTS member_of_edge ON TABLE member_of COLUMNS in, out UNIQUE;",
    // WQ-13 B3: permanent fork lineage (D5). No status: a fork is a fact, and
    // a later scope adds a `member_of` edge without consuming this one.
    "DEFINE TABLE IF NOT EXISTS forked_from TYPE RELATION IN repo OUT repo SCHEMAFULL;",
    "DEFINE INDEX IF NOT EXISTS forked_from_edge ON TABLE forked_from COLUMNS in, out UNIQUE;",
    // ── Indexes ─────────────────────────────────────────────────────────────
    "DEFINE INDEX IF NOT EXISTS commit_hash ON TABLE commit COLUMNS hash UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS issue_external ON TABLE issue COLUMNS provider, external_key UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS project_name ON TABLE project COLUMNS name UNIQUE;",
    // WQ-11 T2.1: the `log_file` identity is `(log_source, file_name)`, not the
    // path. Legacy basename rows and the new records share a path during the
    // migration, so the lookup index is deliberately non-unique; dropping the
    // old UNIQUE constraint is the non-destructive half of the re-key.
    "REMOVE INDEX IF EXISTS log_file_path ON TABLE log_file;",
    "DEFINE INDEX IF NOT EXISTS log_file_path ON TABLE log_file COLUMNS path;",
    "DEFINE INDEX IF NOT EXISTS log_file_source ON TABLE log_file COLUMNS log_source;",
    "DEFINE INDEX IF NOT EXISTS log_source_identity ON TABLE log_source COLUMNS project_key, source_id, version_ref UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS log_source_source ON TABLE log_source COLUMNS source_id;",
    "DEFINE INDEX IF NOT EXISTS errortype_hash ON TABLE error_type COLUMNS hash UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS credential_target ON TABLE git_credential COLUMNS target UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS processed_file_hash ON TABLE log_processed_file COLUMNS hash UNIQUE;",
    // B6: the L2 embedding cache is keyed by the exact `{model}:{dim}:{hash}`
    // string — one UNIQUE index enforces it.
    "DEFINE INDEX IF NOT EXISTS embedding_cache_key ON TABLE embedding_cache COLUMNS key UNIQUE;",
    // D12: one row per exact cache key — the UNIQUE index is the server-side
    // backstop behind the deterministic record id.
    "DEFINE INDEX IF NOT EXISTS llm_response_cache_key ON TABLE llm_response_cache COLUMNS key UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS job_status ON TABLE batch_job COLUMNS status;",
    // E16: one active task per (kind, project). UNIQUE ignores NONE, so terminal
    // rows coexist once `active_key` is cleared (live-probed on 4.0).
    "DEFINE INDEX IF NOT EXISTS task_active_key ON TABLE task COLUMNS active_key UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS task_status_kind ON TABLE task COLUMNS status, kind;",
    "DEFINE INDEX IF NOT EXISTS task_project ON TABLE task COLUMNS project, kind;",
    "DEFINE INDEX IF NOT EXISTS task_finished_at ON TABLE task COLUMNS finished_at;",
    "DEFINE INDEX IF NOT EXISTS chunk_batch_id ON TABLE file_chunk COLUMNS batch_id;",
    "DEFINE INDEX IF NOT EXISTS chunk_batch_status ON TABLE file_chunk COLUMNS batch_status;",
    // source_file lookups by path go through the named id components
    // (`WHERE repo = … AND file_path = …` → KeyRangeScan); the old
    // `file_path`/`file_version` secondary indexes duplicated the key.
    // Vector indexes: DiskANN (8-bit quantised codes + exact rerank), cosine,
    // elements stored f16 (coerced from the f32 vectors we write). The five
    // statements below are the **legacy 768** reference: the executable DDL is
    // generated from the configured dimension by
    // [`generate_init_sql_with_dimension`] (see [`DISKANN_INDEXES`]); this list
    // keeps the raw template complete and pins the default.
    "DEFINE INDEX IF NOT EXISTS vector_embedding ON TABLE file_chunk COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
    "DEFINE INDEX IF NOT EXISTS error_embedding ON TABLE error_type COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
    "DEFINE INDEX IF NOT EXISTS memory_embedding ON TABLE memory COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
    "DEFINE INDEX IF NOT EXISTS reasoning_embedding ON TABLE reasoning COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
    "DEFINE INDEX IF NOT EXISTS commit_chunk_embedding ON TABLE commit_chunk COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
    // Lexical channel: one index per field (an index cannot span fields).
    "DEFINE INDEX IF NOT EXISTS memory_title_text ON TABLE memory COLUMNS title FULLTEXT ANALYZER ibis_text BM25;",
    "DEFINE INDEX IF NOT EXISTS memory_content_text ON TABLE memory COLUMNS content FULLTEXT ANALYZER ibis_text BM25;",
    "DEFINE INDEX IF NOT EXISTS file_chunk_content_text ON TABLE file_chunk COLUMNS content FULLTEXT ANALYZER ibis_text BM25;",
    // Memory absorption: new edges
    // supersedes: both endpoints are memory — both lists live on memory.
    "DEFINE TABLE IF NOT EXISTS supersedes TYPE RELATION IN memory OUT memory SCHEMAFULL;",
    "REMOVE FIELD IF EXISTS in ON TABLE supersedes;",
    "REMOVE FIELD IF EXISTS out ON TABLE supersedes;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE supersedes TYPE record<memory> REFERENCE MATERIALIZE INTO memory.supersedes_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE supersedes TYPE record<memory> REFERENCE MATERIALIZE INTO memory.superseded_by_edges;",
    // `derived_from` materializes the memory side only (out is a union).
    // C8: the union includes `memory` so a derived observation can link its
    // member memories (the observation→member edges). The field is
    // REMOVE+DEFINE on every boot, so extending the union is effective on
    // pre-existing databases too.
    "DEFINE TABLE IF NOT EXISTS derived_from TYPE RELATION SCHEMAFULL;",
    "REMOVE FIELD IF EXISTS in ON TABLE derived_from;",
    "REMOVE FIELD IF EXISTS out ON TABLE derived_from;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE derived_from TYPE record<memory> REFERENCE MATERIALIZE INTO memory.derived_from_edges;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE derived_from TYPE record<source_file | file_chunk | commit | issue | memory>;",
    // WQ-9 T1.1: tripartite synapse state on the epistemic edge. The AST and
    // the structural edges never carry decay/access fields; plasticity lives
    // only on `derived_from` and `co_activated`.
    "DEFINE FIELD IF NOT EXISTS synaptic_weight ON TABLE derived_from TYPE float DEFAULT 1.0 MIGRATE EXISTING ROWS AS derived_from_syn_v1 USING 1.0 FALLBACK 1.0;",
    "DEFINE FIELD IF NOT EXISTS glial_trace ON TABLE derived_from TYPE float DEFAULT 0.0 MIGRATE EXISTING ROWS AS derived_from_glial_v1 USING 0.0 FALLBACK 0.0;",
    "DEFINE FIELD IF NOT EXISTS coactivation_count ON TABLE derived_from TYPE int DEFAULT 1 MIGRATE EXISTING ROWS AS derived_from_coact_v1 USING 1 FALLBACK 1;",
    "DEFINE FIELD IF NOT EXISTS last_coactivated_at ON TABLE derived_from TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS last_session_key ON TABLE derived_from TYPE option<string>;",
    // WQ-9 T3.5: the edge's sweep anchor, so a daily decay never compounds
    // (`last_coactivated_at` is the event timestamp, not a decay clock).
    "DEFINE FIELD IF NOT EXISTS last_decay_at ON TABLE derived_from TYPE option<datetime>;",
    // WQ-9 T1.1: co-activation edge (memory → memory|symbol|file_chunk|issue).
    // The id is deterministic (`co_activated:<sha256(in|out)[..16]>`) so the
    // RELATE is idempotent (DELETE + RELATE with an explicit id). REMOVE+DEFINE
    // pins the endpoint types (a plain RELATION table gets generic `record`).
    "DEFINE TABLE IF NOT EXISTS co_activated TYPE RELATION SCHEMAFULL;",
    "REMOVE FIELD IF EXISTS in ON TABLE co_activated;",
    "REMOVE FIELD IF EXISTS out ON TABLE co_activated;",
    "DEFINE FIELD IF NOT EXISTS in ON TABLE co_activated TYPE record<memory>;",
    "DEFINE FIELD IF NOT EXISTS out ON TABLE co_activated TYPE record<memory | symbol | file_chunk | issue>;",
    "DEFINE FIELD IF NOT EXISTS synaptic_weight ON TABLE co_activated TYPE float DEFAULT 1.0;",
    "DEFINE FIELD IF NOT EXISTS glial_trace ON TABLE co_activated TYPE float DEFAULT 0.0;",
    "DEFINE FIELD IF NOT EXISTS coactivation_count ON TABLE co_activated TYPE int DEFAULT 1;",
    "DEFINE FIELD IF NOT EXISTS last_coactivated_at ON TABLE co_activated TYPE option<datetime>;",
    "DEFINE FIELD IF NOT EXISTS last_session_key ON TABLE co_activated TYPE option<string>;",
    // WQ-9 T3.5: sweep anchor (same reason as `derived_from`).
    "DEFINE FIELD IF NOT EXISTS last_decay_at ON TABLE co_activated TYPE option<datetime>;",
    "DEFINE TABLE IF NOT EXISTS part_of_workstream TYPE RELATION IN memory OUT workstream SCHEMAFULL;",
    // Memory absorption: indexes
    "DEFINE INDEX IF NOT EXISTS memory_kind ON TABLE memory COLUMNS kind;",
    "DEFINE INDEX IF NOT EXISTS memory_status ON TABLE memory COLUMNS status;",
    "DEFINE INDEX IF NOT EXISTS memory_visibility ON TABLE memory COLUMNS visibility;",
    "DEFINE INDEX IF NOT EXISTS memory_project ON TABLE memory COLUMNS project;",
    // Layer 3: ancestry prefilter indexes
    "DEFINE INDEX IF NOT EXISTS memory_introduced_in_oid ON TABLE memory COLUMNS project, introduced_in_oid;",
    "DEFINE INDEX IF NOT EXISTS memory_invalidated_at_oid ON TABLE memory COLUMNS project, invalidated_at_oid;",
    // Claim store: withdrawal reconciliation scans by store.
    "DEFINE INDEX IF NOT EXISTS memory_store ON TABLE memory COLUMNS project, store;",
    // WQ-9 T1.1: dynamics indexes. Cluster lookup by (project, scope,
    // anchor_kind) for the hot path and by anchor for the structural pass;
    // access history per memory and per session; co-activation traversal on
    // both endpoints.
    "DEFINE INDEX IF NOT EXISTS memory_cluster_project ON TABLE memory_cluster COLUMNS project, scope, anchor_kind;",
    "DEFINE INDEX IF NOT EXISTS memory_cluster_anchor ON TABLE memory_cluster COLUMNS anchor_kind, anchor_key;",
    // WQ-11 T1.4: idempotency identity and the claim scan.
    "DEFINE INDEX IF NOT EXISTS log_ingest_batch_id ON TABLE log_ingest_batch COLUMNS batch_id UNIQUE;",
    "DEFINE INDEX IF NOT EXISTS log_pending_claim ON TABLE log_pending_notification COLUMNS claim_expires_at;",
    "DEFINE INDEX IF NOT EXISTS memory_access_memory ON TABLE memory_access COLUMNS memory, accessed_at;",
    "DEFINE INDEX IF NOT EXISTS memory_access_session ON TABLE memory_access COLUMNS session_key, accessed_at;",
    // WQ-9 T3.5: the decay sweep walks one tier at a time, oldest sweep first.
    "DEFINE INDEX IF NOT EXISTS memory_tier_decay ON TABLE memory COLUMNS memory_tier, last_decay_at;",
    "DEFINE INDEX IF NOT EXISTS reasoning_tier_decay ON TABLE reasoning COLUMNS memory_tier, last_decay_at;",
    "DEFINE INDEX IF NOT EXISTS co_activated_in ON TABLE co_activated COLUMNS in;",
    "DEFINE INDEX IF NOT EXISTS co_activated_out ON TABLE co_activated COLUMNS out;",
    // WQ-9 T4.1: the invariance pass loads the afferent `derived_from` edges of
    // a bounded candidate batch (`WHERE in IN $ids`); T3.4 reuses the same
    // access path for structural invalidation.
    "DEFINE INDEX IF NOT EXISTS derived_from_in ON TABLE derived_from COLUMNS in;",
];

/// Returns the full SurrealQL script to initialize the database.
///
/// Legacy entry point: delegates to [`generate_init_sql_with_dimension`] with
/// [`EMBEDDING_DIMENSION`], so every pre-WQ-8 call site keeps the 768 default.
pub fn generate_init_sql() -> String {
    generate_init_sql_with_dimension(EMBEDDING_DIMENSION)
}

/// Canonical embedding vector dimension — the **legacy default**.
///
/// WQ-8 makes the dimension configuration-driven (`ai.embedding.dimensions`,
/// default [`EMBEDDING_DIMENSION`]). This constant stays the value every
/// legacy call site keeps using; the five DiskANN index statements are built
/// from the effective dimension, and the store records it in
/// `system:embedding` so a later boot with another dimension is rejected.
pub const EMBEDDING_DIMENSION: usize = 768;

/// One DiskANN vector index: the index name and the table that carries the
/// `embedding` column (the column is always `embedding`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskannIndex {
    pub name: &'static str,
    pub table: &'static str,
}

/// The five vector indexes, in definition order. Their DDL is built from the
/// configured dimension ([`generate_init_sql_with_dimension`]) — never inline
/// literals.
pub const DISKANN_INDEXES: &[DiskannIndex] = &[
    DiskannIndex {
        name: "vector_embedding",
        table: "file_chunk",
    },
    DiskannIndex {
        name: "error_embedding",
        table: "error_type",
    },
    DiskannIndex {
        name: "memory_embedding",
        table: "memory",
    },
    DiskannIndex {
        name: "reasoning_embedding",
        table: "reasoning",
    },
    DiskannIndex {
        name: "commit_chunk_embedding",
        table: "commit_chunk",
    },
];

/// Builds one DiskANN index statement for `dim`.
fn diskann_statement(index: &DiskannIndex, dim: usize) -> String {
    format!(
        "DEFINE INDEX IF NOT EXISTS {} ON TABLE {} COLUMNS embedding DISKANN DIMENSION {} DIST COSINE;",
        index.name, index.table, dim
    )
}

/// [`INIT_STATEMENTS`] with the five legacy DiskANN statements replaced by
/// statements built from `dim`. Order is preserved: the vector block stays
/// between the scalar indexes and the full-text indexes.
fn init_statements_with_dimension(dim: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(INIT_STATEMENTS.len());
    let mut vector_block_written = false;
    for statement in INIT_STATEMENTS {
        if statement.contains("DISKANN") {
            if !vector_block_written {
                out.extend(
                    DISKANN_INDEXES
                        .iter()
                        .map(|index| diskann_statement(index, dim)),
                );
                vector_block_written = true;
            }
            continue;
        }
        out.push((*statement).to_string());
    }
    out
}

/// Returns the full SurrealQL script to initialize a database whose
/// embeddings have `dim` dimensions.
///
/// `dim` must be greater than zero; the `Result`-returning entry points
/// ([`init_schema_with_dimension`], [`ensure_indexes_with_dimension`],
/// [`store_dimension`]) reject zero with
/// [`DbError::InvalidEmbeddingDimension`].
pub fn generate_init_sql_with_dimension(dim: usize) -> String {
    debug_assert!(
        dim > 0,
        "embedding dimension must be greater than zero (checked by the async entry points)"
    );
    let mut out = String::with_capacity(8 * 1024);
    for statement in init_statements_with_dimension(dim) {
        out.push_str(&statement);
        out.push('\n');
    }
    out
}

/// Rejects the only unusable dimension: zero.
fn validate_embedding_dimension(dim: usize) -> Result<(), DbError> {
    if dim == 0 {
        return Err(DbError::InvalidEmbeddingDimension { dimension: dim });
    }
    Ok(())
}

/// `system:embedding` row: the authoritative embedding dimension of the store.
#[derive(Debug, SurrealValue)]
struct SystemEmbeddingRow {
    embedding_dimension: Option<I64>,
}

/// Reads the recorded embedding dimension, if any.
///
/// Pure read — no DDL and no writes — so it is safe for diagnostics and for
/// the settings embedding probe. `None` means the row is absent (greenfield or
/// a pre-WQ-8 store); it never guesses.
pub async fn read_store_dimension(exec: &dyn Executor) -> Result<Option<usize>, DbError> {
    // SurrealDB 4.0 errors on `SELECT … FROM <missing table>`; on a greenfield
    // store the metadata table does not exist yet, which is "no dimension".
    if !table_exists(exec, names::SYSTEM).await? {
        return Ok(None);
    }
    let sql = "SELECT * FROM system:embedding;";
    let outcome = exec.execute(sql).await?;
    let rows: Vec<SystemEmbeddingRow> = outcome.rows(sql)?;
    Ok(rows.into_iter().find_map(|row| {
        row.embedding_dimension
            .and_then(|dim| usize::try_from(dim.get()).ok())
            .filter(|dim| *dim > 0)
    }))
}

/// What the live schema says about the vector index dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VectorIndexState {
    /// No `file_chunk` table yet: a greenfield store.
    Greenfield,
    /// The live DiskANN index reports this dimension.
    Dimension(usize),
    /// The table exists but no DiskANN `DIMENSION` could be read.
    Unreadable,
}

/// Inspects the live schema: is this a greenfield store, and which dimension
/// do the DiskANN indexes actually use?
async fn inspect_vector_index(exec: &dyn Executor) -> Result<VectorIndexState, DbError> {
    if !table_exists(exec, names::FILE_CHUNK).await? {
        return Ok(VectorIndexState::Greenfield);
    }
    let table_info = exec.execute("INFO FOR TABLE file_chunk;").await?;
    let Some(value) = table_info.first() else {
        return Ok(VectorIndexState::Unreadable);
    };
    Ok(match parse_diskann_dimension(&value.to_sql()) {
        Some(dim) => VectorIndexState::Dimension(dim),
        None => VectorIndexState::Unreadable,
    })
}

/// Whether `INFO FOR DB` lists `table`. `INFO FOR DB` works on an empty
/// database, so it is the safe existence probe on this server version.
async fn table_exists(exec: &dyn Executor, table: &str) -> Result<bool, DbError> {
    let outcome = exec.execute("INFO FOR DB;").await?;
    let Some(value) = outcome.first() else {
        return Ok(false);
    };
    Ok(info_lists_table(value, table))
}

/// `INFO FOR DB` lists every table; the structured `tables` object is used
/// when present, with a rendered-text fallback for payload variations.
fn info_lists_table(value: &Value, table: &str) -> bool {
    if let Value::Object(obj) = value {
        if let Some(Value::Object(tables)) = obj.get("tables") {
            return tables.get(table).is_some();
        }
    }
    value.to_sql().contains(&format!("{table}:"))
}

/// Extracts `DIMENSION <n>` from a rendered `INFO FOR TABLE` payload.
///
/// Returns `None` when no dimension is readable **or** when two vector indexes
/// disagree (ambiguous = unreadable, never a guess).
fn parse_diskann_dimension(text: &str) -> Option<usize> {
    let tokens: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    let mut found: Option<usize> = None;
    for (i, token) in tokens.iter().enumerate() {
        if !token.eq_ignore_ascii_case("DIMENSION") {
            continue;
        }
        let Some(dim) = tokens
            .get(i + 1)
            .and_then(|next| next.parse::<usize>().ok())
        else {
            continue;
        };
        match found {
            Some(previous) if previous != dim => return None,
            _ => found = Some(dim),
        }
    }
    found.filter(|dim| *dim > 0)
}

/// Ensures the metadata table/field exist. Idempotent, and safe on both a
/// pre-WQ-8 store (`system` exists without the field) and a greenfield store
/// (`system` is created SCHEMAFULL exactly as the full DDL would).
async fn ensure_dimension_metadata_schema(exec: &dyn Executor) -> Result<(), DbError> {
    exec.execute("DEFINE TABLE IF NOT EXISTS system SCHEMAFULL;")
        .await?;
    exec.execute(
        "DEFINE FIELD IF NOT EXISTS embedding_dimension ON TABLE system TYPE option<int>;",
    )
    .await?;
    Ok(())
}

/// UPSERTs `system:embedding.embedding_dimension` (idempotent).
async fn write_store_dimension(exec: &dyn Executor, dim: usize) -> Result<(), DbError> {
    ensure_dimension_metadata_schema(exec).await?;
    let dimension =
        i64::try_from(dim).map_err(|_| DbError::InvalidEmbeddingDimension { dimension: dim })?;
    let sql = "UPSERT system:embedding SET embedding_dimension = $dimension;";
    exec.smart_query(sql, vars([("dimension", I64(dimension))]))
        .await?;
    Ok(())
}

/// Resolves the authoritative embedding dimension for this store **before any
/// schema DDL runs**, and records it when the store has none yet.
///
/// - metadata row present: must equal `configured`, else
///   [`DbError::EmbeddingDimensionMismatch`];
/// - row absent, no `file_chunk` table: greenfield — `configured` wins and is
///   recorded;
/// - row absent, DiskANN `DIMENSION` readable: must equal `configured` (the
///   pre-WQ-8 upgrade path records it);
/// - row absent, dimension unreadable: only the legacy
///   [`EMBEDDING_DIMENSION`] can be adopted safely, otherwise a mismatch with
///   `store = 0` (unknown).
///
/// Returns the dimension the caller must use for the DDL (equal to
/// `configured` on every success path). Call it before
/// [`init_schema_with_dimension`] so a mismatch is rejected before any DDL
/// runs; `init_schema_with_dimension`/`ensure_indexes_with_dimension` call it
/// again defensively (idempotent).
pub async fn store_dimension(exec: &dyn Executor, configured: usize) -> Result<usize, DbError> {
    validate_embedding_dimension(configured)?;

    if let Some(stored) = read_store_dimension(exec).await? {
        if stored != configured {
            return Err(DbError::EmbeddingDimensionMismatch {
                store: stored,
                configured,
            });
        }
        return Ok(stored);
    }

    match inspect_vector_index(exec).await? {
        VectorIndexState::Greenfield => {
            write_store_dimension(exec, configured).await?;
            Ok(configured)
        }
        VectorIndexState::Dimension(store) if store == configured => {
            write_store_dimension(exec, store).await?;
            Ok(store)
        }
        VectorIndexState::Dimension(store) => {
            Err(DbError::EmbeddingDimensionMismatch { store, configured })
        }
        VectorIndexState::Unreadable if configured == EMBEDDING_DIMENSION => {
            write_store_dimension(exec, configured).await?;
            Ok(configured)
        }
        VectorIndexState::Unreadable => Err(DbError::EmbeddingDimensionMismatch {
            store: 0,
            configured,
        }),
    }
}

/// Initializes the database schema with `dim`-dimensional embeddings.
///
/// The store dimension is validated first (a mismatch is rejected before any
/// DDL runs), then the DDL executes with the five DiskANN indexes built from
/// `dim`, and finally the dimension is recorded in `system:embedding`.
///
/// Unlike the original `InitSchema`, statement failures are propagated instead
/// of only logged: a silently missing `DEFINE` (e.g. a UNIQUE index) breaks
/// dedup and privacy semantics downstream.
pub async fn init_schema_with_dimension(exec: &dyn Executor, dim: usize) -> Result<(), DbError> {
    validate_embedding_dimension(dim)?;
    let dim = store_dimension(exec, dim).await?;
    tracing::info!("Initializing database schema (embedding dimension {dim})...");
    let statements = init_statements_with_dimension(dim);
    // WQ-9 F8: the unconditional `REMOVE FIELD` + `DEFINE FIELD ... MATERIALIZE`
    // pairs re-materialize every edge back-reference list on every boot (~29 s
    // per edge type on a 10k-row store). Keep the pair only when the live
    // definition actually differs (a type change); otherwise `IF NOT EXISTS`
    // makes the DEFINE a no-op and the REMOVE must not force a rebuild.
    let statements = skip_satisfied_field_redefinitions(exec, statements).await?;
    for statement in statements {
        exec.execute(&statement).await?;
    }
    // Idempotent: keeps the metadata row in lockstep with the DDL (greenfield
    // first boot, pre-WQ-8 upgrade, and re-init all land here).
    write_store_dimension(exec, dim).await?;
    tracing::info!("Database schema initialized successfully.");
    Ok(())
}

/// Drops the `REMOVE FIELD IF EXISTS`/`DEFINE FIELD IF NOT EXISTS` pair for a
/// field whose live definition already matches the target.
///
/// The pairs exist to change a field's type (e.g. a union endpoint that cannot
/// materialize). Running them unconditionally is correct but expensive: the
/// DEFINE with `REFERENCE MATERIALIZE INTO` rebuilds the whole back-reference
/// list. The preflight reads `INFO FOR TABLE` once per affected table and
/// compares the rendered definition; a matching field skips both statements.
async fn skip_satisfied_field_redefinitions(
    exec: &dyn Executor,
    statements: Vec<String>,
) -> Result<Vec<String>, DbError> {
    use std::collections::{HashMap, HashSet};

    // (table, field) -> (statement index, target DEFINE)
    let mut targets: HashMap<(String, String), (usize, String)> = HashMap::new();
    for (index, statement) in statements.iter().enumerate() {
        if let Some((table, field)) = parse_define_field(statement) {
            targets.insert((table, field), (index, statement.clone()));
        }
    }
    if targets.is_empty() {
        return Ok(statements);
    }

    let mut info_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut skip: HashSet<usize> = HashSet::new();
    for (index, statement) in statements.iter().enumerate() {
        let Some((table, field)) = parse_remove_field(statement) else {
            continue;
        };
        let Some((target_index, target)) = targets.get(&(table.clone(), field.clone())) else {
            continue;
        };
        if skip.contains(target_index) {
            continue;
        }
        let info = match info_cache.entry(table.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(load_table_info(exec, &table).await?)
            }
        };
        let Some(info) = info else {
            // Greenfield: the table does not exist yet, so keep the pair.
            continue;
        };
        if field_definition_is_current(info, &table, &field, target) {
            tracing::debug!(
                "Schema: {table}.{field} already matches; skipping the materialized redefinition"
            );
            skip.insert(index);
            skip.insert(*target_index);
        }
    }
    Ok(statements
        .into_iter()
        .enumerate()
        .filter_map(|(index, statement)| (!skip.contains(&index)).then_some(statement))
        .collect())
}

/// `REMOVE FIELD IF EXISTS <field> ON TABLE <table>;` → `(table, field)`.
fn parse_remove_field(statement: &str) -> Option<(String, String)> {
    let rest = statement
        .trim()
        .strip_prefix("REMOVE FIELD IF EXISTS ")?
        .strip_suffix(';')?;
    let (field, table) = rest.split_once(" ON TABLE ")?;
    Some((table.trim().to_string(), field.trim().to_string()))
}

/// `DEFINE FIELD IF NOT EXISTS <field> ON TABLE <table> ...;` → `(table, field)`.
fn parse_define_field(statement: &str) -> Option<(String, String)> {
    let rest = statement
        .trim()
        .strip_prefix("DEFINE FIELD IF NOT EXISTS ")?;
    let (field, table) = rest.split_once(" ON TABLE ")?;
    let table = table.split_whitespace().next()?.to_string();
    Some((table, field.trim().to_string()))
}

/// Rendered `INFO FOR TABLE <table>` text, or `None` when the table is absent.
async fn load_table_info(exec: &dyn Executor, table: &str) -> Result<Option<String>, DbError> {
    if !table_exists(exec, table).await? {
        return Ok(None);
    }
    let outcome = exec.execute(&format!("INFO FOR TABLE {table};")).await?;
    Ok(outcome.first().map(|value| value.to_sql()))
}

/// Whether the rendered `INFO FOR TABLE` payload already declares `field` with
/// the target's type and materialization destination.
///
/// The engine renders the live definition with backticks around some table
/// names and an `ON DELETE IGNORE` reference clause, so the comparison
/// normalizes those away and compares the two semantic parts: the `TYPE` and
/// the `MATERIALIZE INTO` destination.
fn field_definition_is_current(info: &str, table: &str, field: &str, target: &str) -> bool {
    let normalize = |text: &str| {
        text.replace('`', "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let info = normalize(info);
    let target = normalize(target);
    let Some(type_start) = target.find(" TYPE ") else {
        return false;
    };
    let after_type = &target[type_start + " TYPE ".len()..];
    let type_end = after_type
        .find(" REFERENCE")
        .or_else(|| after_type.find(" PERMISSIONS"))
        .or_else(|| after_type.find(';'))
        .unwrap_or(after_type.len());
    let target_type = after_type[..type_end].trim();
    if target_type.is_empty() {
        return false;
    }
    let target_materialize = target
        .find(" MATERIALIZE INTO ")
        .map(|index| {
            let rest = &target[index + " MATERIALIZE INTO ".len()..];
            rest.split(" PERMISSIONS")
                .next()
                .unwrap_or(rest)
                .trim_end_matches(';')
                .trim()
        })
        .filter(|value| !value.is_empty());

    let marker = format!("DEFINE FIELD {field} ON {table} ");
    let Some(start) = info.find(&marker) else {
        return false;
    };
    let current = &info[start..];
    let current = current.split(" PERMISSIONS").next().unwrap_or(current);
    if !current.contains(&format!(" TYPE {target_type}")) {
        return false;
    }
    match target_materialize {
        Some(destination) => current.contains(&format!(" MATERIALIZE INTO {destination}")),
        // WQ-13 B6: a target without `MATERIALIZE INTO` is current only when
        // the live definition has none either; otherwise the pair must run to
        // drop a legacy materialization (same type, no destination).
        None => !current.contains(" MATERIALIZE INTO "),
    }
}

/// Initializes the database schema with the legacy 768-dimensional default.
pub async fn init_schema(exec: &dyn Executor) -> Result<(), DbError> {
    init_schema_with_dimension(exec, EMBEDDING_DIMENSION).await
}

/// Re-runs the DDL with `dim`-dimensional DiskANN indexes, after validating
/// the store dimension (same contract as [`init_schema_with_dimension`]).
pub async fn ensure_indexes_with_dimension(exec: &dyn Executor, dim: usize) -> Result<(), DbError> {
    validate_embedding_dimension(dim)?;
    let dim = store_dimension(exec, dim).await?;
    tracing::info!("Ensuring database indexes (embedding dimension {dim})...");
    let statements = init_statements_with_dimension(dim);
    let statements = skip_satisfied_field_redefinitions(exec, statements).await?;
    for statement in statements {
        exec.execute(&statement).await?;
    }
    Ok(())
}

/// Re-runs the DDL with the legacy 768-dimensional default.
pub async fn ensure_indexes(exec: &dyn Executor) -> Result<(), DbError> {
    ensure_indexes_with_dimension(exec, EMBEDDING_DIMENSION).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{QueryOutcome, Vars};
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// Minimal `Executor` double for the dimension contract: answers the
    /// metadata read and the `INFO FOR` probes, records every other statement
    /// (DDL) and the dimension UPSERTs.
    struct FakeDb {
        stored: Mutex<Option<usize>>,
        /// `None` = `file_chunk` absent (greenfield); `Some(None)` = table
        /// present without a readable DiskANN dimension; `Some(Some(n))` =
        /// readable `DIMENSION n`.
        file_chunk: Option<Option<usize>>,
        statements: Mutex<Vec<String>>,
        writes: Mutex<Vec<usize>>,
    }

    impl FakeDb {
        fn greenfield() -> Self {
            FakeDb {
                stored: Mutex::new(None),
                file_chunk: None,
                statements: Mutex::new(Vec::new()),
                writes: Mutex::new(Vec::new()),
            }
        }

        /// Metadata row + live index at `dim` (a normally initialized store).
        fn with_stored(dim: usize) -> Self {
            let mut db = FakeDb::greenfield();
            db.file_chunk = Some(Some(dim));
            *db.stored.lock().unwrap() = Some(dim);
            db
        }

        /// Pre-WQ-8 store: live 768 index, no metadata row.
        fn with_index_only(dim: usize) -> Self {
            let mut db = FakeDb::greenfield();
            db.file_chunk = Some(Some(dim));
            db
        }

        /// `file_chunk` exists but exposes no DiskANN dimension.
        fn with_unreadable_index() -> Self {
            let mut db = FakeDb::greenfield();
            db.file_chunk = Some(None);
            db
        }

        fn statements(&self) -> Vec<String> {
            self.statements.lock().unwrap().clone()
        }

        fn writes(&self) -> Vec<usize> {
            self.writes.lock().unwrap().clone()
        }

        fn ddl_statements(&self) -> Vec<String> {
            self.statements()
                .into_iter()
                .filter(|sql| !sql.starts_with("SELECT ") && !sql.starts_with("INFO "))
                .collect()
        }
    }

    fn dimension_row(dim: usize) -> Value {
        let mut row: BTreeMap<String, I64> = BTreeMap::new();
        row.insert("embedding_dimension".to_string(), I64(dim as i64));
        Value::from_t(row)
    }

    fn info_db(file_chunk: bool, system: bool) -> Value {
        let mut tables: BTreeMap<String, String> = BTreeMap::new();
        if file_chunk {
            tables.insert(
                "file_chunk".to_string(),
                "DEFINE TABLE file_chunk SCHEMAFULL;".to_string(),
            );
        }
        if system {
            tables.insert(
                "system".to_string(),
                "DEFINE TABLE system SCHEMAFULL;".to_string(),
            );
        }
        let mut root: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        root.insert("tables".to_string(), tables);
        Value::from_t(root)
    }

    fn info_table(dim: Option<usize>) -> Value {
        let mut indexes: BTreeMap<String, String> = BTreeMap::new();
        indexes.insert(
            "file_chunk_content_text".to_string(),
            "DEFINE INDEX file_chunk_content_text ON file_chunk COLUMNS content \
             FULLTEXT ANALYZER ibis_text BM25;"
                .to_string(),
        );
        if let Some(dim) = dim {
            indexes.insert(
                "vector_embedding".to_string(),
                format!(
                    "DEFINE INDEX vector_embedding ON file_chunk COLUMNS embedding \
                     DISKANN DIMENSION {dim} DIST COSINE;"
                ),
            );
        }
        let mut root: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        root.insert("indexes".to_string(), indexes);
        Value::from_t(root)
    }

    #[async_trait]
    impl Executor for FakeDb {
        async fn execute(&self, sql: &str) -> Result<QueryOutcome, DbError> {
            let trimmed = sql.trim();
            if trimmed.starts_with("SELECT * FROM system:embedding") {
                let stored = *self.stored.lock().unwrap();
                let result = match stored {
                    Some(dim) => dimension_row(dim),
                    None => Value::None,
                };
                return Ok(QueryOutcome::Single(result));
            }
            if trimmed == "INFO FOR DB;" {
                let system = self.stored.lock().unwrap().is_some();
                return Ok(QueryOutcome::Single(info_db(
                    self.file_chunk.is_some(),
                    system,
                )));
            }
            if trimmed == "INFO FOR TABLE file_chunk;" {
                return Ok(QueryOutcome::Single(info_table(self.file_chunk.flatten())));
            }
            self.statements.lock().unwrap().push(trimmed.to_string());
            Ok(QueryOutcome::Single(Value::None))
        }

        async fn smart_query(&self, sql: &str, vars: Vars) -> Result<QueryOutcome, DbError> {
            if sql.starts_with("UPSERT system:embedding") {
                if let Some(Value::Number(number)) = vars.get("dimension") {
                    if let Some(dim) = number.to_int() {
                        self.writes.lock().unwrap().push(dim as usize);
                        *self.stored.lock().unwrap() = Some(dim as usize);
                    }
                }
            }
            self.execute(sql).await
        }
    }

    /// The legacy default is pinned: every pre-WQ-8 call site keeps 768.
    #[test]
    fn embedding_dimension_constant_is_legacy_default() {
        assert_eq!(EMBEDDING_DIMENSION, 768);
    }

    /// The raw template still pins the five legacy 768 indexes (the executable
    /// DDL is generated; this catches a hand-edit of the template).
    #[test]
    fn raw_template_pins_the_five_legacy_768_indexes() {
        let diskann: Vec<&str> = INIT_STATEMENTS
            .iter()
            .copied()
            .filter(|s| s.contains("DISKANN"))
            .collect();
        assert_eq!(
            diskann.len(),
            5,
            "expected the five embedding DiskANN indexes: {diskann:?}"
        );
        for stmt in diskann {
            assert!(
                stmt.contains("DIMENSION 768"),
                "legacy DiskANN statement drifted from 768: {stmt}"
            );
        }
    }

    /// `generate_init_sql()` is the 768 specialization of the generator.
    #[test]
    fn legacy_init_sql_matches_generated_768() {
        let legacy = generate_init_sql();
        assert_eq!(
            legacy,
            generate_init_sql_with_dimension(EMBEDDING_DIMENSION)
        );
        assert_eq!(legacy.matches("DISKANN").count(), 5);
        for statement in [
            "DEFINE INDEX IF NOT EXISTS vector_embedding ON TABLE file_chunk COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
            "DEFINE INDEX IF NOT EXISTS error_embedding ON TABLE error_type COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
            "DEFINE INDEX IF NOT EXISTS memory_embedding ON TABLE memory COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
            "DEFINE INDEX IF NOT EXISTS reasoning_embedding ON TABLE reasoning COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
            "DEFINE INDEX IF NOT EXISTS commit_chunk_embedding ON TABLE commit_chunk COLUMNS embedding DISKANN DIMENSION 768 DIST COSINE;",
        ] {
            assert!(legacy.contains(statement), "missing legacy statement: {statement}");
        }
    }

    /// Config↔DDL: a custom dimension rewrites all five statements, none keep
    /// the legacy literal.
    #[test]
    fn custom_dimension_rewrites_all_diskann_statements() {
        let sql = generate_init_sql_with_dimension(1024);
        assert_eq!(sql.matches("DISKANN").count(), 5);
        assert!(sql.contains("DIMENSION 1024"));
        assert!(
            !sql.contains("DIMENSION 768"),
            "the legacy 768 literal must not leak into a 1024 DDL"
        );
        for index in DISKANN_INDEXES {
            let expected = format!(
                "DEFINE INDEX IF NOT EXISTS {} ON TABLE {} COLUMNS embedding DISKANN DIMENSION 1024 DIST COSINE;",
                index.name, index.table
            );
            assert!(sql.contains(&expected), "missing {expected}");
        }
    }

    /// The metadata field is declared on the `system` table (SCHEMAFULL: an
    /// undeclared write would fail loudly at boot).
    #[test]
    fn system_embedding_dimension_field_is_declared() {
        assert!(INIT_STATEMENTS.iter().any(|s| s.contains(
            "DEFINE FIELD IF NOT EXISTS embedding_dimension ON TABLE system TYPE option<int>;"
        )));
    }

    #[test]
    fn parse_diskann_dimension_reads_unambiguous_values_only() {
        assert_eq!(
            parse_diskann_dimension("DEFINE INDEX x ... DISKANN DIMENSION 768 DIST COSINE"),
            Some(768)
        );
        assert_eq!(parse_diskann_dimension("no vector index here"), None);
        assert_eq!(parse_diskann_dimension("DIMENSION 0"), None);
        assert_eq!(
            parse_diskann_dimension("DIMENSION 768 ... DIMENSION 1024"),
            None,
            "disagreeing indexes are unreadable, never a guess"
        );
    }

    #[tokio::test]
    async fn store_dimension_greenfield_records_configured() {
        let db = FakeDb::greenfield();
        assert_eq!(store_dimension(&db, 1024).await.expect("greenfield"), 1024);
        assert_eq!(db.writes(), vec![1024]);
        assert_eq!(read_store_dimension(&db).await.expect("read"), Some(1024));
    }

    #[tokio::test]
    async fn store_dimension_accepts_matching_metadata_without_writing() {
        let db = FakeDb::with_stored(1024);
        assert_eq!(store_dimension(&db, 1024).await.expect("match"), 1024);
        assert!(db.writes().is_empty(), "no rewrite expected");
        assert!(db.statements().is_empty(), "no DDL expected");
    }

    #[tokio::test]
    async fn store_dimension_rejects_mismatch_before_any_ddl() {
        let db = FakeDb::with_stored(768);
        let err = store_dimension(&db, 1024).await.expect_err("mismatch");
        assert!(matches!(
            err,
            DbError::EmbeddingDimensionMismatch {
                store: 768,
                configured: 1024
            }
        ));
        assert!(
            db.statements().is_empty(),
            "the mismatch must be rejected before DDL: {:?}",
            db.statements()
        );
        assert!(db.writes().is_empty());
    }

    #[tokio::test]
    async fn store_dimension_adopts_readable_index_dimension() {
        let db = FakeDb::with_index_only(768);
        assert_eq!(store_dimension(&db, 768).await.expect("upgrade"), 768);
        assert_eq!(db.writes(), vec![768], "the metadata row is recorded");

        let db = FakeDb::with_index_only(768);
        let err = store_dimension(&db, 1024).await.expect_err("mismatch");
        assert!(matches!(
            err,
            DbError::EmbeddingDimensionMismatch {
                store: 768,
                configured: 1024
            }
        ));
        assert!(db.writes().is_empty());
    }

    #[tokio::test]
    async fn store_dimension_unreadable_index_only_accepts_768() {
        let db = FakeDb::with_unreadable_index();
        assert_eq!(store_dimension(&db, 768).await.expect("legacy"), 768);
        assert_eq!(db.writes(), vec![768]);

        let db = FakeDb::with_unreadable_index();
        let err = store_dimension(&db, 1024).await.expect_err("unknown");
        assert!(matches!(
            err,
            DbError::EmbeddingDimensionMismatch {
                store: 0,
                configured: 1024
            }
        ));
        assert!(db.writes().is_empty());
    }

    #[tokio::test]
    async fn store_dimension_rejects_zero() {
        let db = FakeDb::greenfield();
        let err = store_dimension(&db, 0).await.expect_err("zero");
        assert!(matches!(
            err,
            DbError::InvalidEmbeddingDimension { dimension: 0 }
        ));
        assert!(db.statements().is_empty());
    }

    #[tokio::test]
    async fn init_schema_with_dimension_rejects_mismatch_before_ddl() {
        let db = FakeDb::with_stored(768);
        let err = init_schema_with_dimension(&db, 1024)
            .await
            .expect_err("mismatch");
        assert!(matches!(
            err,
            DbError::EmbeddingDimensionMismatch {
                store: 768,
                configured: 1024
            }
        ));
        assert!(
            db.statements().is_empty(),
            "no DDL must run on a mismatched store: {:?}",
            db.statements()
        );
    }

    #[tokio::test]
    async fn init_schema_with_dimension_uses_custom_dimension() {
        let db = FakeDb::greenfield();
        init_schema_with_dimension(&db, 1024)
            .await
            .expect("init 1024");
        let statements = db.statements();
        let diskann: Vec<&String> = statements
            .iter()
            .filter(|s| s.contains("DISKANN"))
            .collect();
        assert_eq!(diskann.len(), 5);
        for statement in diskann {
            assert!(
                statement.contains("DIMENSION 1024"),
                "unexpected statement: {statement}"
            );
        }
        assert!(!db.writes().is_empty());
        assert!(db.writes().iter().all(|dim| *dim == 1024));
        assert_eq!(read_store_dimension(&db).await.expect("read"), Some(1024));
    }

    #[tokio::test]
    async fn init_schema_keeps_the_768_default() {
        let db = FakeDb::greenfield();
        init_schema(&db).await.expect("init legacy");
        let statements = db.ddl_statements();
        assert!(statements
            .iter()
            .filter(|s| s.contains("DISKANN"))
            .all(|s| s.contains("DIMENSION 768")));
        assert!(db.writes().iter().all(|dim| *dim == 768));
    }

    #[tokio::test]
    async fn ensure_indexes_with_dimension_rejects_mismatch() {
        let db = FakeDb::with_stored(768);
        let err = ensure_indexes_with_dimension(&db, 1024)
            .await
            .expect_err("mismatch");
        assert!(matches!(
            err,
            DbError::EmbeddingDimensionMismatch {
                store: 768,
                configured: 1024
            }
        ));
        assert!(db.statements().is_empty());
    }

    /// WQ-9 T1.1: the dynamics DDL is part of the template (a hand-edit that
    /// drops a field or an index must fail here, not only in the live gate).
    #[test]
    fn wq9_dynamics_ddl_is_declared() {
        let ddl = generate_init_sql();
        for (table, fields) in [
            (
                "memory",
                &[
                    "memory_tier",
                    "surprise_score",
                    "residual_surprise",
                    "momentum_acc",
                    "relevance_weight",
                    "decay_rate",
                    "last_accessed_at",
                    "access_count",
                    "pinned",
                    "last_decay_at",
                    "promotion_score",
                    "structural_state",
                    "anchor_hash",
                    "surprise_updated_at",
                ][..],
            ),
            (
                "reasoning",
                &[
                    "memory_tier",
                    "surprise_score",
                    "momentum_acc",
                    "relevance_weight",
                    "decay_rate",
                    "last_accessed_at",
                    "access_count",
                    "pinned",
                    "last_decay_at",
                ][..],
            ),
            (
                "memory_cluster",
                &[
                    "project",
                    "scope",
                    "anchor_kind",
                    "anchor_key",
                    "slots",
                    "slot_weights",
                    "momentum_vec",
                    "momentum_acc",
                    "member_count",
                    "surprise_mean",
                    "surprise_m2",
                    "last_event_at",
                    "last_reflection_at",
                    "reflection_cooldown_secs",
                    "created_at",
                    "updated_at",
                ][..],
            ),
            (
                "memory_access",
                &[
                    "memory",
                    "session_key",
                    "actor",
                    "channel",
                    "query_hash",
                    "score",
                    "accessed_at",
                ][..],
            ),
            (
                "co_activated",
                &[
                    "in",
                    "out",
                    "synaptic_weight",
                    "glial_trace",
                    "coactivation_count",
                    "last_coactivated_at",
                    "last_session_key",
                    "last_decay_at",
                ][..],
            ),
            (
                "derived_from",
                &[
                    "synaptic_weight",
                    "glial_trace",
                    "coactivation_count",
                    "last_coactivated_at",
                    "last_session_key",
                    "last_decay_at",
                ][..],
            ),
        ] {
            for field in fields {
                assert!(
                    ddl.contains(&format!(
                        "DEFINE FIELD IF NOT EXISTS {field} ON TABLE {table} TYPE"
                    )),
                    "missing {table}.{field} in the DDL template"
                );
            }
        }
        for index in [
            "memory_cluster_project",
            "memory_cluster_anchor",
            "memory_access_memory",
            "memory_access_session",
            "memory_tier_decay",
            "reasoning_tier_decay",
            "co_activated_in",
            "co_activated_out",
            "derived_from_in",
        ] {
            assert!(
                ddl.contains(&format!("DEFINE INDEX IF NOT EXISTS {index} ON TABLE")),
                "missing index {index} in the DDL template"
            );
        }
        for table in [
            "file_chunk",
            "source_file",
            "symbol",
            "issue",
            "workstream",
            "changed",
            "implements",
            "coupled_with",
            "related_to",
            "part_of_workstream",
        ] {
            for field in [
                "relevance_weight",
                "decay_rate",
                "access_count",
                "last_accessed_at",
            ] {
                assert!(
                    !ddl.contains(&format!("{field} ON TABLE {table} TYPE")),
                    "{table}.{field} must never exist (decay is memory-only)"
                );
            }
        }
    }

    /// WQ-13 B2: the first-class session contract is part of the template.
    /// A hand-edit that drops the binding UNIQUE or the per-capture commit
    /// field must fail here, not only in the live gate.
    #[test]
    fn wq13_b2_session_ddl_is_declared() {
        let ddl = generate_init_sql();
        for field in [
            "repo",
            "external_id",
            "harness",
            "actor",
            "branch",
            "start_commit",
            "started_at",
            "ended_at",
        ] {
            assert!(
                ddl.contains(&format!(
                    "DEFINE FIELD IF NOT EXISTS {field} ON TABLE session TYPE"
                )),
                "missing session.{field} in the DDL template"
            );
        }
        assert!(
            ddl.contains(
                "DEFINE INDEX IF NOT EXISTS session_binding ON TABLE session COLUMNS repo, harness, external_id UNIQUE"
            ),
            "the bind-once UNIQUE (repo, harness, external_id) is required"
        );
        assert!(
            ddl.contains(
                "DEFINE INDEX IF NOT EXISTS session_external ON TABLE session COLUMNS repo, external_id"
            ),
            "the read-path (repo, external_id) index is required"
        );
        assert!(
            ddl.contains(
                "DEFINE INDEX IF NOT EXISTS session_repo_started ON TABLE session COLUMNS repo, started_at"
            ),
            "the per-repo session timeline index is required"
        );
        assert!(
            ddl.contains(
                "DEFINE FIELD IF NOT EXISTS session_commit ON TABLE memory TYPE option<string>"
            ),
            "memory.session_commit carries the per-capture commit"
        );
    }

    /// WQ-13 B3: the scope graph is part of the template. The legacy
    /// `member_of` declaration is gone, the scope/membership fields and the
    /// permanent fork lineage are declared, and no `forked_from.status` can
    /// appear.
    #[test]
    fn wq13_b3_scope_ddl_is_declared() {
        let ddl = generate_init_sql();
        assert!(
            !ddl.contains(
                "DEFINE TABLE IF NOT EXISTS member_of TYPE RELATION IN symbol OUT community"
            ),
            "the unused symbol/community membership must be replaced"
        );
        assert!(
            ddl.contains(
                "DEFINE TABLE OVERWRITE member_of TYPE RELATION IN repo | memory OUT scope SCHEMAFULL"
            ),
            "member_of is the repo|memory -> scope edge and must OVERWRITE the old type"
        );
        for field in ["name", "kind", "status", "created_at"] {
            assert!(
                ddl.contains(&format!(
                    "DEFINE FIELD IF NOT EXISTS {field} ON TABLE scope TYPE"
                )),
                "missing scope.{field} in the DDL template"
            );
        }
        assert!(
            ddl.contains(
                "DEFINE INDEX IF NOT EXISTS scope_name ON TABLE scope COLUMNS name UNIQUE"
            ),
            "scope.name must be UNIQUE (the home-scope idempotency key)"
        );
        for field in ["role", "status", "created_at"] {
            assert!(
                ddl.contains(&format!(
                    "DEFINE FIELD IF NOT EXISTS {field} ON TABLE member_of TYPE"
                )),
                "missing member_of.{field} in the DDL template"
            );
        }
        for index in ["member_of_in", "member_of_out"] {
            assert!(
                ddl.contains(&format!(
                    "DEFINE INDEX IF NOT EXISTS {index} ON TABLE member_of COLUMNS"
                )),
                "missing {index} on member_of"
            );
        }
        assert!(
            ddl.contains(
                "DEFINE INDEX IF NOT EXISTS member_of_edge ON TABLE member_of COLUMNS in, out UNIQUE"
            ),
            "one membership per (in, out)"
        );
        assert!(
            ddl.contains(
                "DEFINE TABLE IF NOT EXISTS forked_from TYPE RELATION IN repo OUT repo SCHEMAFULL"
            ),
            "forked_from is repo -> repo"
        );
        assert!(
            ddl.contains(
                "DEFINE INDEX IF NOT EXISTS forked_from_edge ON TABLE forked_from COLUMNS in, out UNIQUE"
            ),
            "fork lineage is recorded once per (child, parent)"
        );
        assert!(
            !ddl.contains("DEFINE FIELD IF NOT EXISTS status ON TABLE forked_from"),
            "fork lineage is permanent: forked_from has no status"
        );
    }

    /// The B6 L2 cache table carries a UNIQUE index on the cache key - a
    /// silently missing UNIQUE would let duplicate rows pile up.
    #[test]
    fn embedding_cache_key_index_is_unique() {
        assert!(INIT_STATEMENTS.iter().any(|s| {
            s.contains("embedding_cache_key")
                && s.contains("UNIQUE")
                && s.contains("embedding_cache")
        }));
    }

    /// D12: the response-cache table and its UNIQUE key index are declared
    /// together (schema and store adapter drift would silently disable hits).
    #[test]
    fn llm_response_cache_table_and_key_index() {
        assert!(INIT_STATEMENTS.iter().any(|s| {
            s.contains("DEFINE TABLE IF NOT EXISTS llm_response_cache") && s.contains("SCHEMAFULL")
        }));
        for field in ["key", "response", "finish_reason", "created_at"] {
            assert!(
                INIT_STATEMENTS.iter().any(|s| s.contains(&format!(
                    "DEFINE FIELD IF NOT EXISTS {field} ON TABLE llm_response_cache"
                ))),
                "missing llm_response_cache field {field}"
            );
        }
        assert!(INIT_STATEMENTS.iter().any(|s| {
            s.contains("llm_response_cache_key")
                && s.contains("UNIQUE")
                && s.contains("llm_response_cache")
        }));
    }

    /// WQ-11 T2.1: `log_source` and the new `log_file` identity are part of the
    /// template, and the path index is deliberately **not** UNIQUE anymore (the
    /// legacy basename rows coexist with the new records during the re-key).
    #[test]
    fn wq11_log_source_and_file_identity_ddl_is_declared() {
        let ddl = generate_init_sql();
        for field in [
            "project",
            "project_key",
            "source_id",
            "version_ref",
            "version_source",
            "confidence",
            "resolved_commit",
            "branch",
            "env",
            "host",
            "warnings",
            "created_at",
            "updated_at",
        ] {
            assert!(
                ddl.contains(&format!(
                    "DEFINE FIELD IF NOT EXISTS {field} ON TABLE log_source TYPE"
                )),
                "missing log_source.{field} in the DDL template"
            );
        }
        for field in ["log_source", "file_name", "version_ref"] {
            assert!(
                ddl.contains(&format!(
                    "DEFINE FIELD IF NOT EXISTS {field} ON TABLE log_file TYPE"
                )),
                "missing log_file.{field} in the DDL template"
            );
        }
        assert!(
            ddl.contains(
                "DEFINE INDEX IF NOT EXISTS log_source_identity ON TABLE log_source \
                 COLUMNS project_key, source_id, version_ref UNIQUE;"
            ),
            "the log_source identity must be unique per (project, source, version)"
        );
        assert!(
            ddl.contains(
                "DEFINE INDEX IF NOT EXISTS log_file_path ON TABLE log_file COLUMNS path;"
            ),
            "the log_file path lookup index must exist"
        );
        assert!(
            !ddl.contains(
                "DEFINE INDEX IF NOT EXISTS log_file_path ON TABLE log_file COLUMNS path UNIQUE;"
            ),
            "log_file.path must not be UNIQUE after the T2.1 re-key"
        );
        assert!(
            ddl.contains("REMOVE INDEX IF EXISTS log_file_path ON TABLE log_file;"),
            "an existing UNIQUE path index must be dropped on upgrade"
        );
    }

    /// F8: the boot preflight recognizes a live materialized definition and
    /// skips the REMOVE+DEFINE pair. The rendered INFO text carries backticks
    /// and an `ON DELETE IGNORE` clause that must not defeat the match.
    #[test]
    fn field_definition_is_current_ignores_rendering_noise() {
        let info = "fields: { \
            in: 'DEFINE FIELD in ON changed TYPE record<`commit`> REFERENCE ON DELETE IGNORE \
                 MATERIALIZE INTO commit.changed_edges PERMISSIONS FULL', \
            out: 'DEFINE FIELD out ON changed TYPE record<source_file> REFERENCE ON DELETE IGNORE \
                  MATERIALIZE INTO source_file.changed_edges PERMISSIONS FULL' }";
        let target_in = "DEFINE FIELD IF NOT EXISTS in ON TABLE changed TYPE record<commit> \
                         REFERENCE MATERIALIZE INTO commit.changed_edges;";
        let target_out =
            "DEFINE FIELD IF NOT EXISTS out ON TABLE changed TYPE record<source_file> \
                          REFERENCE MATERIALIZE INTO source_file.changed_edges;";
        assert!(field_definition_is_current(
            info, "changed", "in", target_in
        ));
        assert!(field_definition_is_current(
            info, "changed", "out", target_out
        ));

        // A union endpoint that cannot materialize must still be redefined.
        let union_target =
            "DEFINE FIELD IF NOT EXISTS in ON TABLE changed TYPE record<repo | source_file>;";
        assert!(!field_definition_is_current(
            info,
            "changed",
            "in",
            union_target
        ));
        // WQ-13 B6 regression: the SAME type with a target that has no
        // `MATERIALIZE INTO` must still run the pair when the live field
        // materializes — dropping a legacy destination is a real change.
        let drop_materialization =
            "DEFINE FIELD IF NOT EXISTS in ON TABLE changed TYPE record<commit>;";
        assert!(!field_definition_is_current(
            info,
            "changed",
            "in",
            drop_materialization
        ));
        // The same target is current once the live definition has no
        // materialization clause.
        let plain_info = "fields: { \
            in: 'DEFINE FIELD in ON changed TYPE record<commit> PERMISSIONS FULL' }";
        assert!(field_definition_is_current(
            plain_info,
            "changed",
            "in",
            drop_materialization
        ));
        // A different materialization destination is a real change.
        let moved_target = "DEFINE FIELD IF NOT EXISTS in ON TABLE changed TYPE record<commit> \
                            REFERENCE MATERIALIZE INTO other.changed_edges;";
        assert!(!field_definition_is_current(
            info,
            "changed",
            "in",
            moved_target
        ));
        // A missing field must run the pair.
        assert!(!field_definition_is_current(
            info, "changed", "missing", target_in
        ));
    }

    #[test]
    fn field_redefinition_pairs_are_parsed() {
        assert_eq!(
            parse_remove_field("REMOVE FIELD IF EXISTS in ON TABLE changed;"),
            Some(("changed".to_string(), "in".to_string()))
        );
        assert_eq!(
            parse_define_field(
                "DEFINE FIELD IF NOT EXISTS in ON TABLE changed TYPE record<commit> \
                 REFERENCE MATERIALIZE INTO commit.changed_edges;"
            ),
            Some(("changed".to_string(), "in".to_string()))
        );
        assert_eq!(parse_remove_field("DEFINE TABLE changed;"), None);
    }
}
