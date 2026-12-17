//! CLI command tree and MCP payload construction.
//!
//! built the tree by hand with one `flag.NewFlagSet` per subcommand and a
//! `switch` dispatcher; this crate uses clap derive with the **same subcommand
//! names, flag names, defaults and custom error messages**, so each
//! subcommand still maps 1:1 onto a single MCP tool call:
//!
//! | CLI | MCP tool |
//! |---|---|
//! | `ask` | `ask_project` |
//! | `ingest code` / `ingest git` | `ingest_code` / `init_project` |
//! | `ticket search|my-issues|get|create|update|comment|assign|transition|resolve|close|reopen|list-statuses|list-projects` | `ticket_*` |
//! | `pr create` / `pr complete` | `repo_pr_create` / `repo_pr_complete` |
//! | `logs analyze` | `analyze_logs` |
//! | `credentials add` | `git_configure_credentials` |
//! | `memory add` (untyped) | `provide_collaborative_memory` |
//! | `memory add` (any typed flag) | `memory_add` |
//! | `memory search/expand/update/delete/history/rule/rules/state/failures/why/session/capture/share/bootstrap-git-store/rebuild-git-notes` | `memory_*` / `store_rule` / `get_rules` / ... |
//! | `outcome add` | `save_reasoning_outcome` |
//! | `optimize` | `optimize_knowledge` |
//!
//! Faithful behaviors preserved from
//! - Usage/validation failures carry the exact message text (as
//!   [`CliError::Usage`]; printed to stdout + exit 1).
//! - Numeric args (`limit`, `depth`, `iterations`, `confidence`) travel as
//!   JSON floats, mirroring the `float64(...)` conversions (the server arg
//!   helpers read `float64` — ).
//! - `pr complete --delete-branch/--squash` send the **string** `"true"`
//!   because the server declares `WithString("delete_source_branch")` and
//!   parses via `getBoolArg` — parity wart.
//! - `memory add` with an explicitly-set flag (even `--confidence 0`) routes
//!   to the typed `memory_add` tool; untouched flags route to the legacy
//!   `provide_collaborative_memory`.
//! - `ticket search --limit` (default 20) and `optimize --iterations`
//!   (default 10) are always sent, even when untouched.
//! - Empty-string flags are treated as absent (`if *x != ""` pattern).

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use serde_json::{json, Map, Value};

use ibis_search::memory::harness::{first_event_timestamp, Harness};

use crate::memory_project::{self, ProjectOptions, ProjectTarget};
use crate::{CliError, ToolCallPayload};

type Args = Map<String, Value>;

/// Parsed CLI (`ibis <command> [options]`) — clap equivalent of 's
/// `ExecuteCLI` switch. `help`/`-h`/`--help` come from clap likewise's
/// hardcoded cases; an unknown subcommand is clap's `unrecognized subcommand`
/// error (stderr, exit 2) instead of the stdout + exit 1 (L-A07).
#[derive(Debug, Parser)]
#[command(
    name = "ibis",
    about = "Ibis Assistant CLI (MCP Streamable HTTP POST /mcp)",
    disable_version_flag = true
)]
pub struct Cli {
    /// Dispatched subcommand.
    #[command(subcommand)]
    pub command: Command,
}

/// Root subcommands, mirroring.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Ask a reasoning question about indexed code
    Ask {
        /// Question about the indexed code
        query: Option<String>,
        /// Context branch or commit
        #[arg(long)]
        branch: Option<String>,
    },
    /// Sync/index code or Git history
    Ingest {
        #[command(subcommand)]
        kind: IngestKind,
    },
    /// Tickets on Redmine / Jira / Azure DevOps
    Ticket {
        #[command(subcommand)]
        action: TicketAction,
    },
    /// Pull requests
    Pr {
        #[command(subcommand)]
        action: PrAction,
    },
    /// Analyze log text
    Logs {
        #[command(subcommand)]
        action: LogsAction,
    },
    /// Persist Git credentials
    Credentials {
        #[command(subcommand)]
        action: CredentialsAction,
    },
    /// Typed memories: add, search, expand, update, delete, history, rule, rules, state, failures, why, session, capture, share, bootstrap-git-store, rebuild-git-notes
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Save reasoning outcomes
    Outcome {
        #[command(subcommand)]
        action: OutcomeAction,
    },
    /// RAFT knowledge-base optimization
    Optimize {
        /// RAFT iterations
        #[arg(long, default_value_t = 10)]
        iterations: i64,
    },
    /// Capture the current session from a harness hook payload on stdin
    Hook {
        /// Harness id: cursor|copilot|claude-code|opencode
        harness: String,
        /// Project name override (default: IBIS_PROJECT, then server resolution)
        #[arg(long)]
        project: Option<String>,
        /// Session id override (default: from the hook payload)
        #[arg(long = "session-id")]
        session_id: Option<String>,
    },
}

/// `ingest` targets.
#[derive(Debug, Subcommand)]
pub enum IngestKind {
    /// Index the local code tree
    Code {
        /// Local repository path
        #[arg(long)]
        path: Option<String>,
    },
    /// Sync/index Git history (bootstrap a project)
    Git {
        /// Project name (required)
        #[arg(long)]
        name: Option<String>,
        /// Git origin URL (required)
        #[arg(long)]
        url: Option<String>,
        /// Branch to track (required)
        #[arg(long)]
        branch: Option<String>,
        /// Specific commit (optional)
        #[arg(long)]
        commit: Option<String>,
    },
}

/// `ticket` actions.
#[derive(Debug, Subcommand)]
pub enum TicketAction {
    /// Search tickets
    Search {
        /// Provider (redmine/jira/azure_devops)
        #[arg(long)]
        provider: Option<String>,
        /// Text search query
        #[arg(long)]
        query: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
        /// Status
        #[arg(long)]
        status: Option<String>,
        /// Result limit
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    /// Search issues assigned to the caller
    MyIssues {
        /// Provider (redmine/jira/azure_devops)
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
    },
    /// Get one ticket by ID
    Get {
        /// Ticket ID
        id: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
    },
    /// Create a ticket
    Create {
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key (required)
        #[arg(long)]
        project: Option<String>,
        /// Ticket title (required)
        #[arg(long)]
        title: Option<String>,
        /// Description
        #[arg(long)]
        desc: Option<String>,
        /// Priority
        #[arg(long)]
        priority: Option<String>,
    },
    /// Update a ticket
    Update {
        /// Ticket ID
        id: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
        /// Comment or notes
        #[arg(long)]
        notes: Option<String>,
        /// Status
        #[arg(long)]
        status: Option<String>,
        /// Assignee
        #[arg(long)]
        assignee: Option<String>,
    },
    /// Comment on a ticket
    Comment {
        /// Ticket ID
        id: Option<String>,
        /// Comment text
        comment: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
    },
    /// Assign a ticket
    Assign {
        /// Ticket ID
        id: Option<String>,
        /// Assignee
        assignee: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
    },
    /// Transition a ticket
    Transition {
        /// Ticket ID
        id: Option<String>,
        /// Transition name
        transition: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
    },
    /// Mark a ticket resolved
    Resolve {
        /// Ticket ID
        id: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
        /// Comment
        #[arg(long)]
        notes: Option<String>,
    },
    /// Mark a ticket closed
    Close {
        /// Ticket ID
        id: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
        /// Comment
        #[arg(long)]
        notes: Option<String>,
    },
    /// Reopen a ticket
    Reopen {
        /// Ticket ID
        id: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
        /// Comment
        #[arg(long)]
        notes: Option<String>,
    },
    /// List a project's ticket statuses
    ListStatuses {
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project key
        #[arg(long)]
        project: Option<String>,
    },
    /// List the provider's projects
    ListProjects {
        /// Provider
        #[arg(long)]
        provider: Option<String>,
    },
}

/// `pr` actions.
#[derive(Debug, Subcommand)]
pub enum PrAction {
    /// Create a pull request
    Create {
        /// Provider (azure_devops)
        #[arg(long)]
        provider: Option<String>,
        /// Project name
        #[arg(long)]
        project: Option<String>,
        /// Git origin URL
        #[arg(long)]
        url: Option<String>,
        /// Repository name
        #[arg(long)]
        repo: Option<String>,
        /// Source branch (required)
        #[arg(long)]
        source: Option<String>,
        /// Target branch
        #[arg(long)]
        target: Option<String>,
        /// PR title
        #[arg(long)]
        title: Option<String>,
        /// PR description
        #[arg(long)]
        desc: Option<String>,
    },
    /// Complete a pull request
    Complete {
        /// PR ID
        pr_id: Option<String>,
        /// Provider
        #[arg(long)]
        provider: Option<String>,
        /// Project name
        #[arg(long)]
        project: Option<String>,
        /// Repository name
        #[arg(long)]
        repo: Option<String>,
        /// Delete the source branch
        #[arg(long)]
        delete_branch: bool,
        /// Squash merge
        #[arg(long)]
        squash: bool,
    },
}

/// `logs` actions.
#[derive(Debug, Subcommand)]
pub enum LogsAction {
    /// Analyze log text
    Analyze {
        /// Project name (required)
        #[arg(long)]
        project: Option<String>,
        /// Log file name (optional)
        #[arg(long)]
        file: Option<String>,
        /// Log text to analyze (required)
        #[arg(long)]
        text: Option<String>,
    },
}

/// `credentials` actions.
#[derive(Debug, Subcommand)]
pub enum CredentialsAction {
    /// Persist credentials for a repository domain or URL
    Add {
        /// Repository domain or URL (required)
        #[arg(long)]
        target: Option<String>,
        /// Provider: github, gitlab, azure_devops, generic
        #[arg(long, default_value = "generic")]
        provider: String,
        /// Auth type: token, basic, ssh
        #[arg(long = "auth-type", default_value = "token")]
        auth_type: String,
        /// Token / password (required for token/basic)
        #[arg(long)]
        token: Option<String>,
        /// Username (optional)
        #[arg(long)]
        username: Option<String>,
        /// SSH private key (required for ssh)
        #[arg(long = "ssh-key")]
        ssh_key: Option<String>,
    },
}

/// Output shape for `ibis memory session`.
///
/// `json` keeps the historical `load_session_context` payload. `text` and
/// `cursor` render the bounded recall block consumed by the session-start
/// hooks (Copilot merges `text` with its contract; Cursor reads
/// `{"additional_context": "..."}` from the command hook).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SessionFormat {
    Json,
    Text,
    Cursor,
}

/// Visibility scope for the bounded recall block.
///
/// `team` is the only safe scope for a shared hook: personal memories are
/// local-only and must never be injected into a team/cloud context. `all` is
/// for an interactive local operator who explicitly asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SessionVisibility {
    Team,
    All,
}

/// `memory` actions.
#[derive(Debug, Subcommand)]
pub enum MemoryAction {
    /// Add a memory (typed flags route to the typed tool, rest to the legacy one)
    Add {
        /// Project name (required)
        #[arg(long)]
        project: Option<String>,
        /// Memory text (required)
        #[arg(long)]
        text: Option<String>,
        /// Optional kind (uses typed memory_add when set)
        #[arg(long)]
        kind: Option<String>,
        /// Optional title (typed memory_add only)
        #[arg(long)]
        title: Option<String>,
        /// Optional comma-separated tags (typed memory_add only)
        #[arg(long)]
        tags: Option<String>,
        /// Optional visibility: team|personal (typed memory_add only)
        #[arg(long)]
        visibility: Option<String>,
        /// Optional confidence from 0.0 to 1.0 (typed memory_add only)
        #[arg(long)]
        confidence: Option<f64>,
    },
    /// Search memories
    Search {
        /// Query text
        query: Option<String>,
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// Optional comma-separated kind filter
        #[arg(long)]
        kind: Option<String>,
        /// Optional status filter
        #[arg(long)]
        status: Option<String>,
        /// team|personal|all
        #[arg(long)]
        visibility: Option<String>,
        /// Optional comma-separated tag filter
        #[arg(long)]
        tags: Option<String>,
        /// Optional max results
        #[arg(long, default_value_t = 0)]
        limit: i64,
    },
    /// Expand a memory's neighborhood
    Expand {
        /// Memory ID
        id: Option<String>,
        /// Optional traversal depth
        #[arg(long, default_value_t = 0)]
        depth: i64,
    },
    /// Update a memory
    Update {
        /// Memory ID
        id: Option<String>,
        /// Optional new content
        #[arg(long)]
        content: Option<String>,
        /// Optional new title
        #[arg(long)]
        title: Option<String>,
        /// Optional new kind
        #[arg(long)]
        kind: Option<String>,
        /// Optional new status
        #[arg(long)]
        status: Option<String>,
        /// Optional comma-separated replacement tags
        #[arg(long)]
        tags: Option<String>,
        /// Optional new visibility
        #[arg(long)]
        visibility: Option<String>,
    },
    /// Delete a memory
    Delete {
        /// Memory ID
        id: Option<String>,
        /// Permanently delete instead of archiving
        #[arg(long)]
        hard: bool,
    },
    /// Show a memory's supersession history
    History {
        /// Memory ID or subject
        id: Option<String>,
        /// Optional supersession traversal depth (default 1, max 5)
        #[arg(long, default_value_t = 0)]
        depth: i64,
    },
    /// Review the pending queue or accept/archive one memory
    Review {
        /// list|accept|archive (default list)
        action: Option<String>,
        /// Memory ID (accept|archive)
        id: Option<String>,
        /// Project name (list filter)
        #[arg(long)]
        project: Option<String>,
        /// Optional comma-separated kind filter (list)
        #[arg(long)]
        kind: Option<String>,
        /// Optional reviewer note
        #[arg(long)]
        note: Option<String>,
        /// Optional evidence reference
        #[arg(long)]
        evidence: Option<String>,
        /// Optional confidence override (accept)
        #[arg(long)]
        confidence: Option<f64>,
        /// Optional max results (list)
        #[arg(long, default_value_t = 0)]
        limit: i64,
    },
    /// Evidence-gated promotion of one memory
    Promote {
        /// Memory ID
        id: Option<String>,
        /// Optional confidence override (must still meet 0.75)
        #[arg(long)]
        confidence: Option<f64>,
        /// Optional explicit reason (decision/rule/constraint)
        #[arg(long)]
        reason: Option<String>,
        /// Optional evidence reference
        #[arg(long)]
        evidence: Option<String>,
    },
    /// Store a rule
    Rule {
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// Rule title (required)
        #[arg(long)]
        title: Option<String>,
        /// Rule text (required)
        #[arg(long)]
        content: Option<String>,
        /// Optional comma-separated tags
        #[arg(long)]
        tags: Option<String>,
        /// Optional branch
        #[arg(long)]
        branch: Option<String>,
    },
    /// Get stored rules
    Rules {
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// Optional semantic filter
        #[arg(long)]
        query: Option<String>,
        /// Optional comma-separated tag filter
        #[arg(long)]
        tags: Option<String>,
        /// Optional max results
        #[arg(long, default_value_t = 0)]
        limit: i64,
    },
    /// Get or set the working state
    State {
        #[command(subcommand)]
        action: StateAction,
    },
    /// Recent failure memories
    Failures {
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// Optional comma-separated kind filter (default fix,gotcha)
        #[arg(long)]
        kind: Option<String>,
        /// Duration like 7d/30d (default 30d)
        #[arg(long)]
        since: Option<String>,
        /// Optional max results
        #[arg(long, default_value_t = 0)]
        limit: i64,
    },
    /// Ask why a file/symbol/issue changed
    Why {
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// File path subject
        #[arg(long)]
        file: Option<String>,
        /// Symbol name subject
        #[arg(long)]
        symbol: Option<String>,
        /// Issue ID subject
        #[arg(long)]
        issue: Option<String>,
        /// Optional max memories returned
        #[arg(long, default_value_t = 0)]
        limit: i64,
    },
    /// Load session context; `--format text|cursor` emits a bounded recall block
    Session {
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// Optional branch
        #[arg(long)]
        branch: Option<String>,
        /// Workspace path used to derive the project name (hook-friendly)
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Read the harness hook payload from stdin and use its workspace root
        #[arg(long = "hook-payload")]
        hook_payload: bool,
        /// Max memories in the recall block (default 5, cap 20; text/cursor only)
        #[arg(long)]
        limit: Option<usize>,
        /// Max characters in the recall block (default 2400, cap 8000; text/cursor only)
        #[arg(long = "max-chars")]
        max_chars: Option<usize>,
        /// team|all (default team for recall formats, all for json)
        #[arg(long)]
        visibility: Option<SessionVisibility>,
        /// json|text|cursor (default json)
        #[arg(long)]
        format: Option<SessionFormat>,
    },
    /// Capture an observation or a deterministic session delta
    Capture {
        /// Observation text (raw capture; omit with --transcript/--digest)
        text: Option<String>,
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// agent|tool|user (default agent for raw, tool for session)
        #[arg(long)]
        source: Option<String>,
        /// Optional session identifier (required for --transcript/--digest)
        #[arg(long = "session-id")]
        session_id: Option<String>,
        /// Harness id for session capture (cursor|copilot|claude-code|opencode|synthetic)
        #[arg(long)]
        harness: Option<String>,
        /// Canonical JSONL transcript path for session capture (`-` = stdin)
        #[arg(long)]
        transcript: Option<String>,
        /// Prebuilt bounded digest (alternative to --transcript)
        #[arg(long)]
        digest: Option<String>,
        /// Turn/generation id for session capture (default 0)
        #[arg(long = "turn-id")]
        turn_id: Option<String>,
        /// team|personal (session capture only)
        #[arg(long)]
        visibility: Option<String>,
        /// Whether the turn completed normally (session capture; default true)
        #[arg(long)]
        completed: Option<bool>,
        /// Repository root for the session repo snapshot (default: cwd)
        #[arg(long)]
        repo: Option<String>,
        /// Skip the git snapshot and capture transcript signals only
        #[arg(long = "no-repo-state")]
        no_repo_state: bool,
    },
    /// Change a memory's visibility
    Share {
        /// Memory ID
        id: Option<String>,
        /// New visibility (team|personal)
        visibility: Option<String>,
    },
    /// Render durable claims into .ibis/claims/ with one bootstrap commit
    BootstrapGitStore {
        /// Project name (optional when unambiguous)
        #[arg(long)]
        project: Option<String>,
        /// Report the planned claim files without writing or committing
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Reconcile refs/notes/ibis-claims from the Surreal claim index
    RebuildGitNotes {
        /// Project name (optional when unambiguous)
        #[arg(long)]
        project: Option<String>,
        /// Report the planned note writes without changing the notes ref
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Project durable team memory into AGENTS.md / CLAUDE.md (one-way)
    Project {
        /// Target file: agents-md | claude-md
        #[arg(long)]
        target: String,
        /// Project name (default: basename of the target file's directory)
        #[arg(long)]
        project: Option<String>,
        /// Destination file (default: <cwd>/<target file>)
        #[arg(long)]
        path: Option<PathBuf>,
        /// Include rows with this branch (empty branch always included)
        #[arg(long)]
        branch: Option<String>,
        /// Report whether the block is present and up to date (exit 1 if not)
        #[arg(long)]
        check: bool,
        /// Print the rendered block without writing
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
}

/// `memory state` actions.
#[derive(Debug, Subcommand)]
pub enum StateAction {
    /// Set the working state
    Set {
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// Optional branch
        #[arg(long)]
        branch: Option<String>,
        /// Current task/working state (required)
        #[arg(long)]
        content: Option<String>,
    },
    /// Get the working state
    Get {
        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,
        /// Optional branch
        #[arg(long)]
        branch: Option<String>,
    },
}

/// `outcome` actions.
#[derive(Debug, Subcommand)]
pub enum OutcomeAction {
    /// Save a reasoning outcome
    Add {
        /// Project name (required)
        #[arg(long)]
        project: Option<String>,
        /// Original question (required)
        #[arg(long)]
        question: Option<String>,
        /// Outcome / conclusion (required)
        #[arg(long)]
        outcome: Option<String>,
        /// Comma-separated useful source IDs (optional)
        #[arg(long)]
        sources: Option<String>,
    },
}

/// Insert a string arg only when set and non-empty.
fn set_str(args: &mut Args, key: &str, value: &Option<String>) {
    if let Some(v) = value {
        if !v.is_empty() {
            args.insert(key.to_string(), Value::String(v.clone()));
        }
    }
}

/// Reads a canonical transcript for `memory capture --transcript`. `-` reads
/// stdin (the hook-friendly form); the 2 MiB cap keeps a malformed path from
/// shipping an unbounded payload to the server.
fn read_transcript(path: &str) -> Result<String, CliError> {
    const MAX_TRANSCRIPT_BYTES: u64 = 2 * 1024 * 1024;
    if path == "-" {
        let mut buffer = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer).map_err(|e| {
            CliError::Io {
                message: format!("reading transcript from stdin: {e}"),
            }
        })?;
        if buffer.len() as u64 > MAX_TRANSCRIPT_BYTES {
            return Err(CliError::Usage(format!(
                "transcript on stdin is larger than {MAX_TRANSCRIPT_BYTES} bytes"
            )));
        }
        return Ok(buffer);
    }
    let metadata = std::fs::metadata(path).map_err(|e| CliError::Io {
        message: format!("reading transcript {path}: {e}"),
    })?;
    if metadata.len() > MAX_TRANSCRIPT_BYTES {
        return Err(CliError::Usage(format!(
            "transcript {path} is larger than {MAX_TRANSCRIPT_BYTES} bytes"
        )));
    }
    std::fs::read_to_string(path).map_err(|e| CliError::Io {
        message: format!("reading transcript {path}: {e}"),
    })
}

/// Hard cap for the hook payload on stdin. The MCP handler caps the
/// transcript itself at 2 MiB; the extra headroom covers the JSON envelope
/// and the OpenCode export object.
const MAX_HOOK_STDIN_BYTES: usize = 4 * 1024 * 1024;

/// Hook-side transcript budget: the server caps the transcript at 2 MiB, so
/// keep headroom for the injected repo snapshot. A longer session keeps its
/// most recent tail instead of failing the whole capture.
const HOOK_TRANSCRIPT_BYTES: u64 = 2 * 1024 * 1024 - 64 * 1024;

/// Reads a transcript for a hook. Unlike [`read_transcript`] (the explicit
/// `memory capture` path, which refuses an oversized file), a long-running
/// session is truncated to its most recent tail: the server's harness readers
/// already fall back to a bounded raw tail, and losing old turns is better than
/// losing the capture entirely.
fn read_hook_transcript(path: &str) -> Result<String, CliError> {
    if path == "-" {
        return read_transcript(path);
    }
    let metadata = std::fs::metadata(path).map_err(|e| CliError::Io {
        message: format!("reading transcript {path}: {e}"),
    })?;
    if metadata.len() <= HOOK_TRANSCRIPT_BYTES {
        return std::fs::read_to_string(path).map_err(|e| CliError::Io {
            message: format!("reading transcript {path}: {e}"),
        });
    }
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).map_err(|e| CliError::Io {
        message: format!("reading transcript {path}: {e}"),
    })?;
    file.seek(SeekFrom::End(-(HOOK_TRANSCRIPT_BYTES as i64)))
        .map_err(|e| CliError::Io {
            message: format!("seeking transcript {path}: {e}"),
        })?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| CliError::Io {
        message: format!("reading transcript {path}: {e}"),
    })?;
    Ok(tail_after_first_newline(&bytes))
}

/// Drops the (likely partial) first line of a byte tail. A JSONL transcript
/// stays parseable; a single-object export falls back to the server's raw-tail
/// reader.
fn tail_after_first_newline(bytes: &[u8]) -> String {
    let start = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(0, |pos| pos + 1);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-12 T1.1 — deterministic, bounded, fail-open git snapshot
// ─────────────────────────────────────────────────────────────────────────

/// Total budget for the snapshot (all git commands together). A stop hook
/// must never block the agent on a slow/huge repo.
const REPO_SNAPSHOT_BUDGET: Duration = Duration::from_millis(4_000);
/// Per-command cap; the global deadline wins when it is earlier.
const REPO_COMMAND_TIMEOUT: Duration = Duration::from_millis(1_500);
/// `details.repo_state` caps. They mirror `ibis_search::memory::capture`.
const MAX_REPO_FILES: usize = 30;
const MAX_REPO_COMMITS: usize = 10;
const MAX_REPO_PATH_CHARS: usize = 256;
const MAX_REPO_COMMIT_CHARS: usize = 160;
const MAX_REPO_DIFF_CHARS: usize = 800;
const MAX_REPO_NOTE_CHARS: usize = 240;
/// Bound on a single git stream; the rest is drained and discarded.
const MAX_GIT_STREAM_BYTES: usize = 256 * 1024;
/// Base-HEAD state files live outside the repo (no working-tree pollution).
const REPO_STATE_DIR: &str = "ibis-capture";
const REPO_STATE_TTL_SECS: u64 = 7 * 24 * 3600;

/// One deterministic repo snapshot. Flat, scalar-only arrays so the core can
/// store it as `details.repo_state` without a new table.
#[derive(Debug, Clone, serde::Serialize)]
struct RepoSnapshot {
    available: bool,
    coverage: String,
    root: String,
    branch: String,
    head: String,
    base_head: String,
    dirty: bool,
    files: Vec<String>,
    paths: Vec<String>,
    commits: Vec<String>,
    diff_stat: String,
    truncated: bool,
    note: String,
}

impl RepoSnapshot {
    fn unavailable(root: &Path, note: &str) -> Self {
        RepoSnapshot {
            available: false,
            coverage: "transcript_only".to_string(),
            root: bounded_text(&root.to_string_lossy(), MAX_REPO_PATH_CHARS, "..."),
            branch: String::new(),
            head: String::new(),
            base_head: String::new(),
            dirty: false,
            files: Vec::new(),
            paths: Vec::new(),
            commits: Vec::new(),
            diff_stat: String::new(),
            truncated: false,
            note: bounded_text(note, MAX_REPO_NOTE_CHARS, "..."),
        }
    }

    fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            json!({
                "available": false,
                "coverage": "transcript_only",
                "note": "repo snapshot serialization failed",
            })
        })
    }
}

fn bounded_text(value: &str, max_chars: usize, suffix: &str) -> String {
    let value = value.trim();
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let suffix_chars = suffix.chars().count();
    if max_chars <= suffix_chars {
        return value.chars().take(max_chars).collect();
    }
    let mut out: String = value.chars().take(max_chars - suffix_chars).collect();
    out.push_str(suffix);
    out
}

fn repo_root_for(explicit: Option<&str>, fallback: Option<&Path>) -> PathBuf {
    explicit
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| fallback.map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn transcript_mtime(path: Option<&str>) -> Option<SystemTime> {
    let path = path?;
    if path == "-" {
        return None;
    }
    std::fs::metadata(path).ok()?.modified().ok()
}

/// F4 — session start for the first-capture `--since`.
///
/// The first transcript event timestamp (harness-aware) is the session start;
/// the file mtime is only a fallback because it records the *stop* time, so a
/// commit made between the session start and the first stop is not attributed
/// by `--since=<mtime>`. `None` means "no lower bound" (stdin without
/// timestamps, an unreadable transcript): the capture stays fail-open.
fn transcript_session_start(
    raw: Option<&str>,
    harness: &str,
    path: Option<&str>,
) -> Option<SystemTime> {
    raw.and_then(|raw| first_event_timestamp(raw, Harness::parse(harness)))
        .or_else(|| transcript_mtime(path))
}

/// Collects the snapshot. Any git failure returns a `transcript_only`
/// snapshot with a coverage note; it never fails the capture.
fn collect_repo_snapshot(root: &Path, session: &str, since: Option<SystemTime>) -> RepoSnapshot {
    if std::env::var("IBIS_CAPTURE_REPO_STATE")
        .map(|value| value.eq_ignore_ascii_case("off"))
        .unwrap_or(false)
    {
        return RepoSnapshot::unavailable(
            root,
            "repo state disabled by IBIS_CAPTURE_REPO_STATE=off; transcript-only signals",
        );
    }
    let deadline = Instant::now() + REPO_SNAPSHOT_BUDGET;
    let Some(toplevel) = run_git(root, &["rev-parse", "--show-toplevel"], deadline) else {
        return RepoSnapshot::unavailable(
            root,
            "not a git repository; transcript-only signals (reduced coverage)",
        );
    };
    let toplevel = toplevel.trim();
    if toplevel.is_empty() {
        return RepoSnapshot::unavailable(
            root,
            "not a git repository; transcript-only signals (reduced coverage)",
        );
    }
    let repo_root = PathBuf::from(toplevel);
    let branch = run_git(&repo_root, &["rev-parse", "--abbrev-ref", "HEAD"], deadline)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let head = run_git(&repo_root, &["rev-parse", "HEAD"], deadline)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let status = run_git(
        &repo_root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        deadline,
    );
    let (files, paths, status_truncated) = parse_git_status(status.as_deref());
    let diff_stat = if head.is_empty() {
        run_git(
            &repo_root,
            &[
                "diff",
                "--stat",
                "--no-color",
                "--stat-count=20",
                "--stat-width=100",
            ],
            deadline,
        )
    } else {
        run_git(
            &repo_root,
            &[
                "diff",
                "HEAD",
                "--stat",
                "--no-color",
                "--stat-count=20",
                "--stat-width=100",
            ],
            deadline,
        )
    }
    .map(|value| bounded_text(&value.replace('\r', ""), MAX_REPO_DIFF_CHARS, "[...]"))
    .unwrap_or_default();

    let state_path = session_state_path(&repo_root, session);
    let mut base_head = state_path
        .as_ref()
        .map(|path| read_base_head(path))
        .unwrap_or_default();
    // F4: resolve the first-capture commit window before pinning the base.
    // Pinning first would make `base_head == head` and hide every commit made
    // between the session start and this first stop.
    let had_base = !base_head.is_empty();
    let (commits, commits_truncated) = if had_base {
        if base_head == head {
            (Vec::new(), false)
        } else {
            let range = format!("{base_head}..HEAD");
            let from_range = run_git(
                &repo_root,
                &["log", "--format=%h%x09%s", "--max-count=10", &range],
                deadline,
            );
            match from_range {
                Some(raw) => (parse_git_commits(&raw), false),
                None => match since {
                    Some(since) => git_log_since(&repo_root, since, deadline),
                    None => (Vec::new(), false),
                },
            }
        }
    } else if let Some(since) = since {
        // No base OID yet: the session start (first transcript event, else
        // the file mtime) is the only lower bound we have.
        git_log_since(&repo_root, since, deadline)
    } else {
        (Vec::new(), false)
    };
    if let Some(path) = state_path.as_ref() {
        if !had_base && !head.is_empty() {
            write_base_head(path, &head);
            // Pin the base in the snapshot too: the first and a later
            // no-change capture then produce the same digest (idempotency).
            base_head = head.clone();
        }
    }
    let commits_truncated = commits_truncated || commits.len() > MAX_REPO_COMMITS;
    let commits = commits
        .into_iter()
        .take(MAX_REPO_COMMITS)
        .map(|commit| bounded_text(&commit, MAX_REPO_COMMIT_CHARS, "..."))
        .collect::<Vec<_>>();
    let note = if base_head.is_empty() && since.is_none() {
        "no session base; commits created this session are unknown".to_string()
    } else if base_head == head && commits.is_empty() {
        "session base captured; only commits after the base are attributed".to_string()
    } else {
        String::new()
    };
    RepoSnapshot {
        available: true,
        coverage: "git".to_string(),
        root: bounded_text(&repo_root.to_string_lossy(), MAX_REPO_PATH_CHARS, "..."),
        branch: bounded_text(&branch, 128, "..."),
        head: bounded_text(&head, 64, "..."),
        base_head,
        dirty: !files.is_empty(),
        files,
        paths,
        commits,
        diff_stat,
        truncated: status_truncated || commits_truncated,
        note: bounded_text(&note, MAX_REPO_NOTE_CHARS, "..."),
    }
}

fn git_log_since(root: &Path, since: SystemTime, deadline: Instant) -> (Vec<String>, bool) {
    let secs = since
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let since_arg = format!("--since=@{secs}");
    match run_git(
        root,
        &["log", "--format=%h%x09%s", "--max-count=10", &since_arg],
        deadline,
    ) {
        Some(raw) => (parse_git_commits(&raw), false),
        None => (Vec::new(), false),
    }
}

fn parse_git_commits(raw: &str) -> Vec<String> {
    raw.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            Some(line.replace('\t', " "))
        })
        .collect()
}

fn parse_git_status(raw: Option<&str>) -> (Vec<String>, Vec<String>, bool) {
    let Some(raw) = raw else {
        return (Vec::new(), Vec::new(), false);
    };
    let mut files = Vec::new();
    let mut paths = Vec::new();
    let mut truncated = false;
    let mut entries = raw.split('\0').filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        let path = entry[3..].trim();
        if path.is_empty() {
            continue;
        }
        let (display, target) = if status.starts_with('R') || status.starts_with('C') {
            let original = entries.next().unwrap_or("").trim();
            (format!("{status} {original} -> {path}"), path.to_string())
        } else {
            (format!("{status} {path}"), path.to_string())
        };
        if files.len() >= MAX_REPO_FILES {
            truncated = true;
            break;
        }
        if target.chars().count() > MAX_REPO_PATH_CHARS {
            truncated = true;
            continue;
        }
        files.push(display);
        paths.push(target);
    }
    (files, paths, truncated)
}

fn run_git(root: &Path, args: &[&str], deadline: Instant) -> Option<String> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut command = ProcessCommand::new("git");
    command
        .arg("-C")
        .arg(root)
        .arg("--no-pager")
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let stdout_reader = std::thread::spawn(move || read_capped(stdout, MAX_GIT_STREAM_BYTES));
    let stderr_reader = std::thread::spawn(move || read_capped(stderr, 64 * 1024));
    let command_deadline = deadline.min(Instant::now() + REPO_COMMAND_TIMEOUT);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= command_deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };
    let stdout = stdout_reader.join().ok()?;
    let _stderr = stderr_reader.join().ok()?;
    if status.is_some_and(|status| status.success()) {
        Some(stdout)
    } else {
        None
    }
}

fn read_capped(mut reader: impl std::io::Read, cap: usize) -> String {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                if kept.len() < cap {
                    let take = (cap - kept.len()).min(read);
                    kept.extend_from_slice(&chunk[..take]);
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn capture_state_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(REPO_STATE_DIR);
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn fnv1a(value: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn session_state_path(root: &Path, session: &str) -> Option<PathBuf> {
    let session = session.trim();
    if session.is_empty() {
        return None;
    }
    let dir = capture_state_dir()?;
    let root_key = fnv1a(&root.to_string_lossy());
    let session_key = fnv1a(session);
    Some(dir.join(format!("{root_key:016x}-{session_key:016x}.json")))
}

fn read_base_head(path: &Path) -> String {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return String::new();
    };
    let started_at = value.get("started_at").and_then(Value::as_u64).unwrap_or(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    if started_at > 0 && now.saturating_sub(started_at) > REPO_STATE_TTL_SECS {
        return String::new();
    }
    value
        .get("head")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn write_base_head(path: &Path, head: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let body = json!({"head": head, "started_at": now}).to_string();
    if std::fs::write(path, body).is_ok() {
        if let Some(dir) = path.parent() {
            prune_capture_state(dir);
        }
    }
}

fn prune_capture_state(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for (index, entry) in entries.flatten().enumerate() {
        if index > 200 {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if now
            .duration_since(modified)
            .map(|age| age.as_secs() > REPO_STATE_TTL_SECS)
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Appends the canonical `{"type":"repo",…}` record to a JSONL transcript
/// (or the `ibis_repo_state` key to an OpenCode export). Returns `None` for a
/// shape we cannot safely extend: the capture still proceeds transcript-only.
fn inject_repo_state(transcript: &str, snapshot: &RepoSnapshot) -> Option<String> {
    let state = snapshot.to_json();
    let record = json!({"type": "repo", "state": state});
    if transcript.trim_start().starts_with('{') {
        if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(transcript) {
            if map.contains_key("messages") {
                map.insert("ibis_repo_state".to_string(), record["state"].clone());
                return serde_json::to_string(&Value::Object(map)).ok();
            }
            let mut out = transcript.trim_end().to_string();
            out.push('\n');
            out.push_str(&record.to_string());
            out.push('\n');
            return Some(out);
        }
    }
    let first = transcript.lines().find(|line| !line.trim().is_empty())?;
    serde_json::from_str::<Value>(first).ok()?;
    let mut out = transcript.trim_end().to_string();
    out.push('\n');
    out.push_str(&record.to_string());
    out.push('\n');
    Some(out)
}

fn append_repo_to_digest(digest: &str, snapshot: &RepoSnapshot) -> String {
    let mut out = digest.trim_end().to_string();
    out.push_str("\nREPO: ");
    out.push_str(&snapshot.to_json().to_string());
    out
}

/// Reads the hook event JSON from stdin. Empty stdin is valid (a harness may
/// call the hook without a payload); an oversized payload is refused so a
/// broken hook cannot ship an unbounded body.
fn read_hook_stdin() -> Result<String, CliError> {
    let mut buffer = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer).map_err(|e| {
        CliError::Io {
            message: format!("reading hook payload from stdin: {e}"),
        }
    })?;
    if buffer.len() > MAX_HOOK_STDIN_BYTES {
        return Err(CliError::Usage(format!(
            "hook payload on stdin is larger than {MAX_HOOK_STDIN_BYTES} bytes"
        )));
    }
    Ok(buffer)
}

fn hook_string<'a>(event: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| event.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Builds the `capture_session_delta` payload from one harness hook event.
/// `None` means the event carries no transcript (fail-open: the hook exits
/// silently and the session is not captured). `repo` is the snapshot computed
/// by the hook dispatcher; it is injected into the transcript so the server
/// reader and the digest see it.
///
/// Test-friendly entry point: it reads the transcript from the event. The hook
/// dispatcher uses [`hook_capture_payload_with_transcript`] with the body it
/// already read.
#[cfg(test)]
fn hook_capture_payload(
    harness: &str,
    event: &Value,
    project: Option<&str>,
    session_override: Option<&str>,
    repo: Option<&RepoSnapshot>,
) -> Result<Option<ToolCallPayload>, CliError> {
    hook_capture_payload_with_transcript(harness, event, project, session_override, repo, None)
}

/// [`hook_capture_payload`] with the raw transcript already read by the hook
/// dispatcher (it avoids a second 2 MiB read). `None` falls back to reading the
/// event's transcript path/object.
fn hook_capture_payload_with_transcript(
    harness: &str,
    event: &Value,
    project: Option<&str>,
    session_override: Option<&str>,
    repo: Option<&RepoSnapshot>,
    transcript: Option<&str>,
) -> Result<Option<ToolCallPayload>, CliError> {
    let transcript = match transcript {
        Some(raw) => raw.to_string(),
        None => match event
            .get("transcript")
            .or_else(|| event.get("transcript_path"))
            .or_else(|| event.get("transcriptPath"))
        {
            Some(Value::String(path)) if !path.trim().is_empty() => read_transcript(path)?,
            Some(value @ (Value::Object(_) | Value::Array(_))) => serde_json::to_string(value)
                .map_err(|e| CliError::Usage(format!("hook transcript: {e}")))?,
            _ => return Ok(None),
        },
    };
    if transcript.trim().is_empty() {
        return Ok(None);
    }
    let transcript = match repo {
        Some(repo) => inject_repo_state(&transcript, repo).unwrap_or(transcript),
        None => transcript,
    };
    let session = session_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            hook_string(
                event,
                &[
                    "session_id",
                    "sessionId",
                    "conversation_id",
                    "conversationId",
                    "generation_id",
                    "generationId",
                ],
            )
        })
        .unwrap_or("");
    let turn = hook_string(
        event,
        &["generation_id", "generationId", "turn_id", "turnId"],
    )
    .unwrap_or("");
    let completed = match hook_string(
        event,
        &[
            "status",
            "stopReason",
            "stop_reason",
            "reason",
            "final_status",
        ],
    ) {
        Some(value) => !matches!(
            value.to_lowercase().as_str(),
            "aborted" | "abort" | "error" | "timeout" | "user_exit" | "failed"
        ),
        None => true,
    };
    let project = project
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("IBIS_PROJECT")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        });

    let mut arguments = Args::new();
    arguments.insert("transcript".to_string(), json!(transcript));
    arguments.insert("harness".to_string(), json!(harness));
    if !session.is_empty() {
        arguments.insert("session_id".to_string(), json!(session));
    }
    if !turn.is_empty() {
        arguments.insert("turn_id".to_string(), json!(turn));
    }
    arguments.insert("completed".to_string(), json!(completed));
    if let Some(project) = project {
        arguments.insert("project_name".to_string(), json!(project));
    }
    Ok(Some(ToolCallPayload::new(
        "capture_session_delta",
        arguments,
    )))
}

fn hook_session_id(event: &Value, session_override: Option<&str>) -> String {
    session_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            hook_string(
                event,
                &[
                    "session_id",
                    "sessionId",
                    "conversation_id",
                    "conversationId",
                    "generation_id",
                    "generationId",
                ],
            )
            .map(str::to_string)
        })
        .unwrap_or_default()
}

/// Reads the hook's transcript once (path or inline object/array), capped at
/// 2 MiB by [`read_transcript`]. `None` means the event carries no transcript.
fn hook_transcript(event: &Value) -> Result<Option<String>, CliError> {
    match event
        .get("transcript")
        .or_else(|| event.get("transcript_path"))
        .or_else(|| event.get("transcriptPath"))
    {
        Some(Value::String(path)) if !path.trim().is_empty() => {
            read_hook_transcript(path).map(Some)
        }
        Some(value @ (Value::Object(_) | Value::Array(_))) => serde_json::to_string(value)
            .map(Some)
            .map_err(|e| CliError::Usage(format!("hook transcript: {e}"))),
        _ => Ok(None),
    }
}

/// Computes the hook's repo snapshot from the event's cwd/transcript. The
/// kill switch (`IBIS_CAPTURE_REPO_STATE=off`) and every git failure return a
/// `transcript_only` snapshot instead of failing the hook. `transcript` is the
/// already-read raw body: its first event timestamp (F4) is the session start
/// used when no base OID exists.
fn hook_repo_snapshot(
    event: &Value,
    harness: &str,
    session_override: Option<&str>,
    transcript: Option<&str>,
) -> RepoSnapshot {
    let cwd = hook_string(
        event,
        &[
            "cwd",
            "working_directory",
            "workingDirectory",
            "workspace",
            "workspace_root",
            "project_root",
        ],
    );
    let transcript_path = event
        .get("transcript")
        .or_else(|| event.get("transcript_path"))
        .or_else(|| event.get("transcriptPath"))
        .and_then(Value::as_str);
    let session = hook_session_id(event, session_override);
    let root = repo_root_for(None, cwd.map(Path::new));
    let since = transcript_session_start(transcript, harness, transcript_path);
    collect_repo_snapshot(&root, &session, since)
}

/// Hook entry point: reads the event, captures the session, and never prints
/// the MCP result (a harness parses hook stdout as its own decision JSON).
/// Failures are logged to stderr and swallowed so a broken capture can never
/// block the agent.
fn run_hook<F>(harness: &str, project: Option<&str>, session: Option<&str>, caller: F)
where
    F: FnOnce(ToolCallPayload) -> Result<String, CliError>,
{
    let raw = match read_hook_stdin() {
        Ok(raw) => raw,
        Err(err) => {
            eprintln!("ibis hook: {err}");
            return;
        }
    };
    if raw.trim().is_empty() {
        return;
    }
    let event: Value = match serde_json::from_str(&raw) {
        Ok(event) => event,
        Err(err) => {
            eprintln!("ibis hook: invalid hook payload: {err}");
            return;
        }
    };
    // Read the transcript once: the repo snapshot needs its first event
    // timestamp (F4) and the capture payload needs the body.
    let transcript = match hook_transcript(&event) {
        Ok(transcript) => transcript,
        Err(err) => {
            eprintln!("ibis hook: {err}");
            return;
        }
    };
    let repo = if transcript.is_some() {
        Some(hook_repo_snapshot(
            &event,
            harness,
            session,
            transcript.as_deref(),
        ))
    } else {
        None
    };
    match hook_capture_payload_with_transcript(
        harness,
        &event,
        project,
        session,
        repo.as_ref(),
        transcript.as_deref(),
    ) {
        Ok(Some(payload)) => {
            if let Err(err) = caller(payload) {
                eprintln!("ibis hook: capture failed: {err}");
            }
        }
        Ok(None) => {}
        Err(err) => eprintln!("ibis hook: {err}"),
    }
}

/// Insert a numeric arg as a JSON float (the `float64(*n)` conversions).
fn set_num(args: &mut Args, key: &str, value: i64) {
    args.insert(key.to_string(), json!(value as f64));
}

impl Command {
    /// Build the MCP [`ToolCallPayload`] this subcommand maps to, applying the
    /// Scenario: handlers' validation (exact messages, empty-string = absent).
    pub fn tool_call(self) -> Result<ToolCallPayload, CliError> {
        match self {
            Command::Ask { query, branch } => {
                let Some(query) = query else {
                    return Err(CliError::Usage(
                        "Error: provide a question.\nUsage: ibis ask \"your question\" [--branch <branch>]".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("query".to_string(), json!(query));
                set_str(&mut arguments, "branch_or_commit", &branch);
                Ok(ToolCallPayload::new("ask_project", arguments))
            }
            Command::Ingest { kind } => match kind {
                IngestKind::Code { path } => {
                    let mut arguments = Args::new();
                    set_str(&mut arguments, "path", &path);
                    Ok(ToolCallPayload::new("ingest_code", arguments))
                }
                IngestKind::Git {
                    name,
                    url,
                    branch,
                    commit,
                } => {
                    let (name, url, branch) = (
                        name.unwrap_or_default(),
                        url.unwrap_or_default(),
                        branch.unwrap_or_default(),
                    );
                    if name.is_empty() || url.is_empty() || branch.is_empty() {
                        return Err(CliError::Usage(
                            "Error: --name, --url, and --branch are required for Git ingest."
                                .to_string(),
                        ));
                    }
                    let mut arguments = Args::new();
                    arguments.insert("project_name".to_string(), json!(name));
                    arguments.insert("origin_url".to_string(), json!(url));
                    arguments.insert("branch".to_string(), json!(branch));
                    set_str(&mut arguments, "commit", &commit);
                    Ok(ToolCallPayload::new("init_project", arguments))
                }
            },
            Command::Ticket { action } => action.tool_call(),
            Command::Pr { action } => action.tool_call(),
            Command::Logs { action } => action.tool_call(),
            Command::Credentials { action } => action.tool_call(),
            Command::Memory { action } => action.tool_call(),
            Command::Outcome { action } => action.tool_call(),
            Command::Optimize { iterations } => {
                let mut arguments = Args::new();
                set_num(&mut arguments, "iterations", iterations);
                Ok(ToolCallPayload::new("optimize_knowledge", arguments))
            }
            Command::Hook { .. } => Err(CliError::Usage(
                "ibis hook reads its payload from stdin and is handled by the CLI dispatcher"
                    .to_string(),
            )),
        }
    }
}

impl TicketAction {
    fn tool_call(self) -> Result<ToolCallPayload, CliError> {
        // provider/project pairs repeat across actions (the per-action
        // FlagSets share the same flag names and mapping).
        macro_rules! provider_project {
            ($provider:expr, $project:expr, $arguments:expr) => {{
                set_str(&mut $arguments, "provider", &$provider);
                set_str(&mut $arguments, "project_key", &$project);
            }};
        }
        let payload = match self {
            TicketAction::Search {
                provider,
                query,
                project,
                status,
                limit,
            } => {
                let mut arguments = Args::new();
                // Scenario: always sends the limit (default 20), even untouched.
                set_num(&mut arguments, "limit", limit);
                set_str(&mut arguments, "provider", &provider);
                set_str(&mut arguments, "query", &query);
                set_str(&mut arguments, "project_key", &project);
                set_str(&mut arguments, "status", &status);
                ToolCallPayload::new("ticket_search", arguments)
            }
            TicketAction::MyIssues { provider, project } => {
                let mut arguments = Args::new();
                provider_project!(provider, project, arguments);
                ToolCallPayload::new("ticket_search_my", arguments)
            }
            TicketAction::Get {
                id,
                provider,
                project,
            } => {
                let Some(id) = id else {
                    return Err(CliError::Usage("Error: ticket ID is required.".to_string()));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                provider_project!(provider, project, arguments);
                ToolCallPayload::new("ticket_get", arguments)
            }
            TicketAction::Create {
                provider,
                project,
                title,
                desc,
                priority,
            } => {
                let (project, title) = (project.unwrap_or_default(), title.unwrap_or_default());
                if project.is_empty() || title.is_empty() {
                    return Err(CliError::Usage(
                        "Error: --project and --title are required.".to_string(),
                    ));
                }
                let mut arguments = Args::new();
                arguments.insert("project_key".to_string(), json!(project));
                arguments.insert("title".to_string(), json!(title));
                set_str(&mut arguments, "provider", &provider);
                set_str(&mut arguments, "description", &desc);
                set_str(&mut arguments, "priority", &priority);
                ToolCallPayload::new("ticket_create", arguments)
            }
            TicketAction::Update {
                id,
                provider,
                project,
                notes,
                status,
                assignee,
            } => {
                let Some(id) = id else {
                    return Err(CliError::Usage("Error: ticket ID is required.".to_string()));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                provider_project!(provider, project, arguments);
                set_str(&mut arguments, "notes", &notes);
                set_str(&mut arguments, "status", &status);
                set_str(&mut arguments, "assignee", &assignee);
                ToolCallPayload::new("ticket_update", arguments)
            }
            TicketAction::Comment {
                id,
                comment,
                provider,
                project,
            } => {
                let (Some(id), Some(comment)) = (id, comment) else {
                    return Err(CliError::Usage(
                        "Error: ticket ID and comment are required.\nUsage: ibis ticket comment <id> \"comment\" [--provider <p>] [--project <k>]".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                arguments.insert("comment".to_string(), json!(comment));
                provider_project!(provider, project, arguments);
                ToolCallPayload::new("ticket_add_comment", arguments)
            }
            TicketAction::Assign {
                id,
                assignee,
                provider,
                project,
            } => {
                let (Some(id), Some(assignee)) = (id, assignee) else {
                    return Err(CliError::Usage(
                        "Error: ticket ID and assignee are required.\nUsage: ibis ticket assign <id> <assignee> [--provider <p>] [--project <k>]".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                arguments.insert("assignee".to_string(), json!(assignee));
                provider_project!(provider, project, arguments);
                ToolCallPayload::new("ticket_assign", arguments)
            }
            TicketAction::Transition {
                id,
                transition,
                provider,
                project,
            } => {
                let (Some(id), Some(transition)) = (id, transition) else {
                    return Err(CliError::Usage(
                        "Error: ticket ID and transition are required.\nUsage: ibis ticket transition <id> <transition> [--provider <p>] [--project <k>]".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                arguments.insert("transition".to_string(), json!(transition));
                provider_project!(provider, project, arguments);
                ToolCallPayload::new("ticket_transition", arguments)
            }
            TicketAction::Resolve {
                id,
                provider,
                project,
                notes,
            } => {
                let Some(id) = id else {
                    return Err(CliError::Usage("Error: ticket ID is required.".to_string()));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                provider_project!(provider, project, arguments);
                set_str(&mut arguments, "notes", &notes);
                ToolCallPayload::new("ticket_mark_resolved", arguments)
            }
            TicketAction::Close {
                id,
                provider,
                project,
                notes,
            } => {
                let Some(id) = id else {
                    return Err(CliError::Usage("Error: ticket ID is required.".to_string()));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                provider_project!(provider, project, arguments);
                set_str(&mut arguments, "notes", &notes);
                ToolCallPayload::new("ticket_mark_closed", arguments)
            }
            TicketAction::Reopen {
                id,
                provider,
                project,
                notes,
            } => {
                let Some(id) = id else {
                    return Err(CliError::Usage("Error: ticket ID is required.".to_string()));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                provider_project!(provider, project, arguments);
                set_str(&mut arguments, "notes", &notes);
                ToolCallPayload::new("ticket_reopen", arguments)
            }
            TicketAction::ListStatuses { provider, project } => {
                let mut arguments = Args::new();
                provider_project!(provider, project, arguments);
                ToolCallPayload::new("ticket_list_statuses", arguments)
            }
            TicketAction::ListProjects { provider } => {
                let mut arguments = Args::new();
                set_str(&mut arguments, "provider", &provider);
                ToolCallPayload::new("ticket_list_projects", arguments)
            }
        };
        Ok(payload)
    }
}

impl PrAction {
    fn tool_call(self) -> Result<ToolCallPayload, CliError> {
        match self {
            PrAction::Create {
                provider,
                project,
                url,
                repo,
                source,
                target,
                title,
                desc,
            } => {
                let Some(source) = source else {
                    return Err(CliError::Usage("Error: --source is required.".to_string()));
                };
                let mut arguments = Args::new();
                arguments.insert("source_branch".to_string(), json!(source));
                set_str(&mut arguments, "provider", &provider);
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "origin_url", &url);
                set_str(&mut arguments, "repository", &repo);
                set_str(&mut arguments, "target_branch", &target);
                set_str(&mut arguments, "title", &title);
                set_str(&mut arguments, "description", &desc);
                Ok(ToolCallPayload::new("repo_pr_create", arguments))
            }
            PrAction::Complete {
                pr_id,
                provider,
                project,
                repo,
                delete_branch,
                squash,
            } => {
                let Some(pr_id) = pr_id else {
                    return Err(CliError::Usage("Error: PR ID is required.".to_string()));
                };
                let mut arguments = Args::new();
                arguments.insert("pr_id".to_string(), json!(pr_id));
                set_str(&mut arguments, "provider", &provider);
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "repository", &repo);
                // Scenario: sends stringified booleans because the server declares
                // WithString args for these and parses with getBoolArg
                //
                if delete_branch {
                    arguments.insert("delete_source_branch".to_string(), json!("true"));
                }
                if squash {
                    arguments.insert("squash".to_string(), json!("true"));
                }
                Ok(ToolCallPayload::new("repo_pr_complete", arguments))
            }
        }
    }
}

impl LogsAction {
    fn tool_call(self) -> Result<ToolCallPayload, CliError> {
        match self {
            LogsAction::Analyze {
                project,
                file,
                text,
            } => {
                let (project, text) = (project.unwrap_or_default(), text.unwrap_or_default());
                if project.is_empty() || text.is_empty() {
                    return Err(CliError::Usage(
                        "Error: --project and --text are required.".to_string(),
                    ));
                }
                let mut arguments = Args::new();
                arguments.insert("project_name".to_string(), json!(project));
                arguments.insert("log_text".to_string(), json!(text));
                set_str(&mut arguments, "log_file", &file);
                Ok(ToolCallPayload::new("analyze_logs", arguments))
            }
        }
    }
}

impl CredentialsAction {
    fn tool_call(self) -> Result<ToolCallPayload, CliError> {
        match self {
            CredentialsAction::Add {
                target,
                provider,
                auth_type,
                token,
                username,
                ssh_key,
            } => {
                let target = target.unwrap_or_default();
                if target.is_empty() {
                    return Err(CliError::Usage("Error: --target is required.".to_string()));
                }
                // Scenario: unconditionally required --token , which
                // made ssh credentials impossible to configure — the server
                // wants ssh_private_key for ssh auth instead
                // . Validation now matches the
                // server per auth type (L-A01).
                let token_value = token.as_deref().unwrap_or_default();
                let ssh_key_value = ssh_key.as_deref().unwrap_or_default();
                match auth_type.as_str() {
                    "token" | "basic" => {
                        if token_value.is_empty() {
                            return Err(CliError::Usage("Error: --token is required.".to_string()));
                        }
                    }
                    "ssh" if ssh_key_value.is_empty() => {
                        return Err(CliError::Usage(
                            "Error: --ssh-key is required for --auth-type ssh.".to_string(),
                        ));
                    }
                    // Unknown auth types pass through; the server validates
                    // ("Invalid auth_type, must be: token, basic, or ssh").
                    _ => {}
                }
                let mut arguments = Args::new();
                arguments.insert("target".to_string(), json!(target));
                arguments.insert("provider".to_string(), json!(provider));
                arguments.insert("auth_type".to_string(), json!(auth_type));
                // the literal map always carries the token key.
                arguments.insert("token".to_string(), json!(token.unwrap_or_default()));
                set_str(&mut arguments, "username", &username);
                set_str(&mut arguments, "ssh_private_key", &ssh_key);
                Ok(ToolCallPayload::new("git_configure_credentials", arguments))
            }
        }
    }
}

impl MemoryAction {
    fn tool_call(self) -> Result<ToolCallPayload, CliError> {
        match self {
            MemoryAction::Add {
                project,
                text,
                kind,
                title,
                tags,
                visibility,
                confidence,
            } => {
                let (project, text) = (project.unwrap_or_default(), text.unwrap_or_default());
                if project.is_empty() || text.is_empty() {
                    return Err(CliError::Usage(
                        "Error: --project and --text are required.".to_string(),
                    ));
                }
                // Scenario: detects explicitly-set flags via fs.Visit: any typed-only
                // flag (even with an empty value or --confidence 0) routes to
                // memory_add, otherwise the legacy back-compat tool is used
                //
                let typed = kind.is_some()
                    || title.is_some()
                    || tags.is_some()
                    || visibility.is_some()
                    || confidence.is_some();
                if !typed {
                    let mut arguments = Args::new();
                    arguments.insert("project_name".to_string(), json!(project));
                    arguments.insert("memory_text".to_string(), json!(text));
                    return Ok(ToolCallPayload::new(
                        "provide_collaborative_memory",
                        arguments,
                    ));
                }
                let kind_value = match kind {
                    Some(k) if !k.is_empty() => k,
                    _ => "fact".to_string(),
                };
                let mut arguments = Args::new();
                arguments.insert("project_name".to_string(), json!(project));
                arguments.insert("content".to_string(), json!(text));
                arguments.insert("kind".to_string(), json!(kind_value));
                set_str(&mut arguments, "title", &title);
                set_str(&mut arguments, "tags", &tags);
                set_str(&mut arguments, "visibility", &visibility);
                if let Some(confidence) = confidence {
                    arguments.insert("confidence".to_string(), json!(confidence));
                }
                Ok(ToolCallPayload::new("memory_add", arguments))
            }
            MemoryAction::Search {
                query,
                project,
                kind,
                status,
                visibility,
                tags,
                limit,
            } => {
                let Some(query) = query else {
                    return Err(CliError::Usage(
                        "Error: provide a search query.\nUsage: ibis memory search \"query text\" [--project <p>] [--kind <k>] [--status <s>] [--visibility <v>] [--tags <t>] [--limit <n>]".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("query".to_string(), json!(query));
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "kind", &kind);
                set_str(&mut arguments, "status", &status);
                set_str(&mut arguments, "visibility", &visibility);
                set_str(&mut arguments, "tags", &tags);
                if limit > 0 {
                    set_num(&mut arguments, "limit", limit);
                }
                Ok(ToolCallPayload::new("memory_search", arguments))
            }
            MemoryAction::Expand { id, depth } => {
                let Some(id) = id else {
                    return Err(CliError::Usage(
                        "Error: memory ID is required.\nUsage: ibis memory expand <id> [--depth <n>]".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                if depth > 0 {
                    set_num(&mut arguments, "depth", depth);
                }
                Ok(ToolCallPayload::new("memory_expand", arguments))
            }
            MemoryAction::Update {
                id,
                content,
                title,
                kind,
                status,
                tags,
                visibility,
            } => {
                let Some(id) = id else {
                    return Err(CliError::Usage(
                        "Error: memory ID is required.\nUsage: ibis memory update <id> [--content <c>] [--title <t>] [--status <s>] ...".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                set_str(&mut arguments, "content", &content);
                set_str(&mut arguments, "title", &title);
                set_str(&mut arguments, "kind", &kind);
                set_str(&mut arguments, "status", &status);
                set_str(&mut arguments, "tags", &tags);
                set_str(&mut arguments, "visibility", &visibility);
                Ok(ToolCallPayload::new("memory_update", arguments))
            }
            MemoryAction::Delete { id, hard } => {
                let Some(id) = id else {
                    return Err(CliError::Usage(
                        "Error: memory ID is required.\nUsage: ibis memory delete <id> [--hard]"
                            .to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                if hard {
                    arguments.insert("hard".to_string(), json!(true));
                }
                Ok(ToolCallPayload::new("memory_delete", arguments))
            }
            MemoryAction::History { id, depth } => {
                let Some(id) = id else {
                    return Err(CliError::Usage(
                        "Error: memory ID or subject is required.\nUsage: ibis memory history <id-or-subject> [--depth <n>]".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                if depth > 0 {
                    set_num(&mut arguments, "depth", depth);
                }
                Ok(ToolCallPayload::new("memory_history", arguments))
            }
            MemoryAction::Review {
                action,
                id,
                project,
                kind,
                note,
                evidence,
                confidence,
                limit,
            } => {
                let action = action
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| "list".to_string());
                let mut arguments = Args::new();
                arguments.insert("action".to_string(), json!(action));
                set_str(&mut arguments, "id", &id);
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "kind", &kind);
                set_str(&mut arguments, "note", &note);
                set_str(&mut arguments, "evidence", &evidence);
                if let Some(confidence) = confidence {
                    arguments.insert("confidence".to_string(), json!(confidence));
                }
                if limit > 0 {
                    set_num(&mut arguments, "limit", limit);
                }
                Ok(ToolCallPayload::new("memory_review", arguments))
            }
            MemoryAction::Promote {
                id,
                confidence,
                reason,
                evidence,
            } => {
                let Some(id) = id.filter(|value| !value.trim().is_empty()) else {
                    return Err(CliError::Usage(
                        "Error: memory promote requires <id>.\nUsage: ibis memory promote <id> [--confidence <0..1>] [--reason <text>] [--evidence <ref>]".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                if let Some(confidence) = confidence {
                    arguments.insert("confidence".to_string(), json!(confidence));
                }
                set_str(&mut arguments, "reason", &reason);
                set_str(&mut arguments, "evidence", &evidence);
                Ok(ToolCallPayload::new("memory_promote", arguments))
            }
            MemoryAction::Rule {
                project,
                title,
                content,
                tags,
                branch,
            } => {
                let (title, content) = (title.unwrap_or_default(), content.unwrap_or_default());
                if title.is_empty() || content.is_empty() {
                    return Err(CliError::Usage(
                        "Error: --title and --content are required.".to_string(),
                    ));
                }
                let mut arguments = Args::new();
                arguments.insert("title".to_string(), json!(title));
                arguments.insert("content".to_string(), json!(content));
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "tags", &tags);
                set_str(&mut arguments, "branch", &branch);
                Ok(ToolCallPayload::new("store_rule", arguments))
            }
            MemoryAction::Rules {
                project,
                query,
                tags,
                limit,
            } => {
                let mut arguments = Args::new();
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "query", &query);
                set_str(&mut arguments, "tags", &tags);
                if limit > 0 {
                    set_num(&mut arguments, "limit", limit);
                }
                Ok(ToolCallPayload::new("get_rules", arguments))
            }
            MemoryAction::State { action } => match action {
                StateAction::Set {
                    project,
                    branch,
                    content,
                } => {
                    let content = content.unwrap_or_default();
                    if content.is_empty() {
                        return Err(CliError::Usage("Error: --content is required.".to_string()));
                    }
                    let mut arguments = Args::new();
                    arguments.insert("content".to_string(), json!(content));
                    set_str(&mut arguments, "project_name", &project);
                    set_str(&mut arguments, "branch", &branch);
                    Ok(ToolCallPayload::new("set_working_state", arguments))
                }
                StateAction::Get { project, branch } => {
                    let mut arguments = Args::new();
                    set_str(&mut arguments, "project_name", &project);
                    set_str(&mut arguments, "branch", &branch);
                    Ok(ToolCallPayload::new("get_working_state", arguments))
                }
            },
            MemoryAction::Failures {
                project,
                kind,
                since,
                limit,
            } => {
                let mut arguments = Args::new();
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "kind", &kind);
                set_str(&mut arguments, "since", &since);
                if limit > 0 {
                    set_num(&mut arguments, "limit", limit);
                }
                Ok(ToolCallPayload::new("recent_failures", arguments))
            }
            MemoryAction::Why {
                project,
                file,
                symbol,
                issue,
                limit,
            } => {
                if file.as_deref().unwrap_or_default().is_empty()
                    && symbol.as_deref().unwrap_or_default().is_empty()
                    && issue.as_deref().unwrap_or_default().is_empty()
                {
                    return Err(CliError::Usage(
                        "Error: one of --file, --symbol, or --issue is required.".to_string(),
                    ));
                }
                let mut arguments = Args::new();
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "file_path", &file);
                set_str(&mut arguments, "symbol_name", &symbol);
                set_str(&mut arguments, "issue_id", &issue);
                if limit > 0 {
                    set_num(&mut arguments, "limit", limit);
                }
                Ok(ToolCallPayload::new("why_changed", arguments))
            }
            MemoryAction::Session {
                project,
                branch,
                workspace,
                hook_payload,
                ..
            } => {
                let request = resolve_session_request(project, branch, workspace, hook_payload);
                Ok(load_session_payload(&request))
            }
            MemoryAction::Capture {
                text,
                project,
                source,
                session_id,
                harness,
                transcript,
                digest,
                turn_id,
                visibility,
                completed,
                repo,
                no_repo_state,
            } => {
                if let Some(path) = transcript {
                    let transcript = read_transcript(&path)?;
                    let Some(session_id) = session_id.filter(|value| !value.trim().is_empty())
                    else {
                        return Err(CliError::Usage(
                            "Error: --transcript requires --session-id.\nUsage: ibis memory capture --transcript <path> --harness <h> --session-id <id> [--project <p>]".to_string(),
                        ));
                    };
                    let transcript = if no_repo_state {
                        transcript
                    } else {
                        let root = repo_root_for(repo.as_deref(), None);
                        // F4: the first event timestamp is the session start;
                        // the file mtime (the stop time) is only a fallback.
                        let since = transcript_session_start(
                            Some(&transcript),
                            harness.as_deref().unwrap_or("unknown"),
                            Some(&path),
                        );
                        let snapshot = collect_repo_snapshot(&root, &session_id, since);
                        inject_repo_state(&transcript, &snapshot).unwrap_or(transcript)
                    };
                    let harness = harness.or_else(|| Some("unknown".to_string()));
                    let mut arguments = Args::new();
                    arguments.insert("transcript".to_string(), json!(transcript));
                    set_str(&mut arguments, "project_name", &project);
                    set_str(&mut arguments, "harness", &harness);
                    set_str(&mut arguments, "session_id", &Some(session_id));
                    set_str(&mut arguments, "turn_id", &turn_id);
                    set_str(&mut arguments, "source", &source);
                    set_str(&mut arguments, "visibility", &visibility);
                    if let Some(completed) = completed {
                        arguments.insert("completed".to_string(), json!(completed));
                    }
                    return Ok(ToolCallPayload::new("capture_session_delta", arguments));
                }
                if let Some(digest) = digest {
                    let Some(session_id) = session_id.filter(|value| !value.trim().is_empty())
                    else {
                        return Err(CliError::Usage(
                            "Error: --digest requires --session-id.\nUsage: ibis memory capture --digest <text> --harness <h> --session-id <id> [--project <p>]".to_string(),
                        ));
                    };
                    let digest = if no_repo_state {
                        digest
                    } else {
                        let root = repo_root_for(repo.as_deref(), None);
                        let snapshot = collect_repo_snapshot(&root, &session_id, None);
                        append_repo_to_digest(&digest, &snapshot)
                    };
                    let harness = harness.or_else(|| Some("unknown".to_string()));
                    let mut arguments = Args::new();
                    arguments.insert("digest".to_string(), json!(digest));
                    set_str(&mut arguments, "project_name", &project);
                    set_str(&mut arguments, "harness", &harness);
                    set_str(&mut arguments, "session_id", &Some(session_id));
                    set_str(&mut arguments, "turn_id", &turn_id);
                    set_str(&mut arguments, "source", &source);
                    set_str(&mut arguments, "visibility", &visibility);
                    if let Some(completed) = completed {
                        arguments.insert("completed".to_string(), json!(completed));
                    }
                    return Ok(ToolCallPayload::new("capture_session_delta", arguments));
                }
                let Some(text) = text else {
                    return Err(CliError::Usage(
                        "Error: provide the observation text, --transcript <path> or --digest <text>.\nUsage: ibis memory capture \"observation text\" [--project <p>] [--source <s>] [--session-id <id>]\n       ibis memory capture --transcript <path> --harness <h> --session-id <id>".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("text".to_string(), json!(text));
                set_str(&mut arguments, "project_name", &project);
                set_str(&mut arguments, "source", &source);
                set_str(&mut arguments, "session_id", &session_id);
                Ok(ToolCallPayload::new("capture_observation", arguments))
            }
            MemoryAction::Share { id, visibility } => {
                let (Some(id), Some(visibility)) = (id, visibility) else {
                    return Err(CliError::Usage(
                        "Error: memory ID and visibility are required.\nUsage: ibis memory share <id> <visibility>".to_string(),
                    ));
                };
                let mut arguments = Args::new();
                arguments.insert("id".to_string(), json!(id));
                arguments.insert("visibility".to_string(), json!(visibility));
                Ok(ToolCallPayload::new("memory_share", arguments))
            }
            MemoryAction::BootstrapGitStore { project, dry_run } => {
                // Scenario: always sends dry_run (bool), even false
                let mut arguments = Args::new();
                arguments.insert("dry_run".to_string(), json!(dry_run));
                set_str(&mut arguments, "project_name", &project);
                Ok(ToolCallPayload::new(
                    "memory_bootstrap_git_store",
                    arguments,
                ))
            }
            MemoryAction::RebuildGitNotes { project, dry_run } => {
                let mut arguments = Args::new();
                arguments.insert("dry_run".to_string(), json!(dry_run));
                set_str(&mut arguments, "project_name", &project);
                Ok(ToolCallPayload::new("memory_rebuild_git_notes", arguments))
            }
            MemoryAction::Project { .. } => Err(CliError::Usage(
                "memory project is handled by the CLI dispatcher".to_string(),
            )),
        }
    }
}

impl OutcomeAction {
    fn tool_call(self) -> Result<ToolCallPayload, CliError> {
        match self {
            OutcomeAction::Add {
                project,
                question,
                outcome,
                sources,
            } => {
                let (project, question, outcome) = (
                    project.unwrap_or_default(),
                    question.unwrap_or_default(),
                    outcome.unwrap_or_default(),
                );
                if project.is_empty() || question.is_empty() || outcome.is_empty() {
                    return Err(CliError::Usage(
                        "Error: --project, --question, and --outcome are required.".to_string(),
                    ));
                }
                let mut arguments = Args::new();
                arguments.insert("project_name".to_string(), json!(project));
                arguments.insert("question".to_string(), json!(question));
                arguments.insert("outcome_text".to_string(), json!(outcome));
                set_str(&mut arguments, "useful_sources", &sources);
                Ok(ToolCallPayload::new("save_reasoning_outcome", arguments))
            }
        }
    }
}

/// The `memory project` export request: current team rows, JSON format.
fn project_export_payload(project: &str) -> ToolCallPayload {
    let mut arguments = Args::new();
    if !project.trim().is_empty() {
        arguments.insert("project_name".to_string(), json!(project));
    }
    arguments.insert("status".to_string(), json!("current"));
    arguments.insert("visibility".to_string(), json!("team"));
    arguments.insert("format".to_string(), json!("json"));
    ToolCallPayload::new("memory_export", arguments)
}

fn project_cli_error(err: memory_project::ProjectError) -> CliError {
    let message = err.to_string();
    match err {
        memory_project::ProjectError::Io { .. } => CliError::Io { message },
        _ => CliError::CheckUsage { message },
    }
}

/// WQ-12 T1.4: bounded session-start recall.
///
/// The CLI owns selection/formatting; the hooks only run this command and
/// merge its output. Bounds are deliberately small and deterministic: the
/// payload is a handful of current team memories, not a transcript.
const DEFAULT_RECALL_LIMIT: usize = 5;
const MAX_RECALL_LIMIT: usize = 20;
const DEFAULT_RECALL_MAX_CHARS: usize = 2400;
const MIN_RECALL_MAX_CHARS: usize = 200;
const MAX_RECALL_MAX_CHARS: usize = 8000;
/// Keep one long memory from consuming the whole budget.
const MAX_RECALL_ITEM_CHARS: usize = 480;

/// `load_session_context` request for `ibis memory session`.
///
/// `--workspace` and `--hook-payload` exist for the hooks: Cursor runs plugin
/// command hooks from the plugin install directory, so the CLI derives the
/// project from the event's `workspace_roots` instead of relying on the cwd.
#[derive(Debug, Clone)]
struct SessionRequest {
    project: Option<String>,
    branch: Option<String>,
    workspace: Option<PathBuf>,
}

fn resolve_session_request(
    project: Option<String>,
    branch: Option<String>,
    workspace: Option<PathBuf>,
    hook_payload: bool,
) -> SessionRequest {
    let workspace = workspace.or_else(|| {
        if hook_payload {
            read_hook_stdin()
                .ok()
                .and_then(|raw| session_hook_workspace(&raw))
        } else {
            None
        }
    });
    // Resolution order: explicit `--project`, `--workspace`, the hook payload's
    // workspace root, `IBIS_PROJECT`, then the server's own resolution (empty).
    let project = project
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| workspace.as_deref().and_then(workspace_project_name))
        .or_else(|| {
            std::env::var("IBIS_PROJECT")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        });
    SessionRequest {
        project,
        branch,
        workspace,
    }
}

fn load_session_payload(request: &SessionRequest) -> ToolCallPayload {
    let mut arguments = Args::new();
    set_str(&mut arguments, "project_name", &request.project);
    set_str(&mut arguments, "branch", &request.branch);
    ToolCallPayload::new("load_session_context", arguments)
}

/// The CLI resolves `config.json` from its cwd; a Cursor plugin hook runs from
/// the plugin install directory. For `--hook-payload` (the hook form) move to
/// the workspace before the MCP call so a custom daemon port still resolves.
/// Explicit `--workspace` stays side-effect free.
fn use_session_workspace(request: &SessionRequest, hook_payload: bool) {
    if !hook_payload {
        return;
    }
    if let Some(workspace) = request.workspace.as_deref() {
        if workspace.is_dir() {
            let _ = std::env::set_current_dir(workspace);
        }
    }
}

/// First `workspace_roots` entry, then the common cwd aliases. Malformed or
/// empty payloads resolve to `None` (fail-open).
fn session_hook_workspace(raw: &str) -> Option<PathBuf> {
    let event: Value = serde_json::from_str(raw).ok()?;
    if let Some(root) = event
        .get("workspace_roots")
        .and_then(Value::as_array)
        .and_then(|roots| roots.first())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|root| !root.is_empty())
    {
        return Some(PathBuf::from(root));
    }
    for key in ["cwd", "workspace", "project_dir", "projectDir"] {
        if let Some(value) = event
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(PathBuf::from(value));
        }
    }
    None
}

/// Basename of a workspace directory (a file resolves to its parent).
fn workspace_project_name(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let resolved = std::fs::canonicalize(path).ok().or_else(|| {
        let cwd = std::env::current_dir().ok()?;
        Some(cwd.join(path))
    })?;
    let name = if resolved.is_file() {
        resolved.parent()?.file_name()?
    } else {
        resolved.file_name()?
    };
    let name = name.to_string_lossy().trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn run_session_recall<F>(
    payload: ToolCallPayload,
    format: SessionFormat,
    limit: Option<usize>,
    max_chars: Option<usize>,
    visibility: Option<SessionVisibility>,
    caller: F,
) -> Result<(), CliError>
where
    F: FnOnce(ToolCallPayload) -> Result<String, CliError>,
{
    let raw = match caller(payload) {
        Ok(raw) => Some(raw),
        Err(err) => {
            // A Cursor sessionStart command must always emit valid JSON and
            // exit 0; the prompt entry (or an empty additional_context) is
            // the fallback. Copilot's runner catches a non-zero exit itself.
            if format == SessionFormat::Cursor {
                write_stderr_line(&format!("ibis memory session: {err}"));
                None
            } else {
                return Err(err);
            }
        }
    };
    let output = session_recall_output(format, raw.as_deref(), limit, max_chars, visibility);
    match format {
        SessionFormat::Text => {
            write_stdout(&output);
            if !output.is_empty() && !output.ends_with('\n') {
                write_stdout("\n");
            }
        }
        SessionFormat::Cursor => write_stdout_line(&output),
        SessionFormat::Json => write_stdout(&output),
    }
    Ok(())
}

/// Pure output builder (unit-tested): malformed/missing payloads produce an
/// empty recall, never an error.
fn session_recall_output(
    format: SessionFormat,
    raw: Option<&str>,
    limit: Option<usize>,
    max_chars: Option<usize>,
    visibility: Option<SessionVisibility>,
) -> String {
    let recall = raw
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .map(|value| render_recall(&value, limit, max_chars, visibility))
        .unwrap_or_default();
    match format {
        SessionFormat::Cursor => json!({ "additional_context": recall }).to_string(),
        SessionFormat::Text => recall,
        SessionFormat::Json => raw.unwrap_or_default().to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecallItem {
    id: String,
    kind: String,
    title: String,
    content: String,
    priority: usize,
}

impl RecallItem {
    fn line(&self) -> String {
        let body = if self.title.is_empty() {
            self.content.clone()
        } else if self.content.is_empty() || self.content == self.title {
            self.title.clone()
        } else {
            format!("{}: {}", self.title, self.content)
        };
        format!("- [{}] {}", self.kind, body)
    }
}

fn recall_priority(kind: &str) -> Option<usize> {
    match kind {
        "rule" => Some(0),
        "constraint" => Some(1),
        "decision" => Some(2),
        "fix" => Some(3),
        "gotcha" => Some(4),
        _ => None,
    }
}

fn details_review_pending(details: Option<&Value>) -> bool {
    let Some(details) = details else {
        return false;
    };
    let review = match details {
        Value::Object(map) => map
            .get("review")
            .and_then(Value::as_str)
            .map(str::to_string),
        Value::String(raw) => serde_json::from_str::<Value>(raw).ok().and_then(|value| {
            value
                .get("review")
                .and_then(Value::as_str)
                .map(str::to_string)
        }),
        _ => None,
    };
    review.is_some_and(|review| review.trim().eq_ignore_ascii_case("pending"))
}

fn collapse_ws(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn recall_item(row: &Value, visibility: SessionVisibility) -> Option<RecallItem> {
    let object = row.as_object()?;
    let kind = object.get("kind")?.as_str()?.trim().to_ascii_lowercase();
    let priority = recall_priority(&kind)?;
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if status != "current" {
        return None;
    }
    let row_visibility = object
        .get("visibility")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    // Empty visibility is legacy team data. `team` is the shared-hook default;
    // personal rows never enter it.
    if visibility == SessionVisibility::Team
        && !row_visibility.is_empty()
        && row_visibility != "team"
    {
        return None;
    }
    // Defense in depth: T1.3's default read paths already hide pending rows.
    if details_review_pending(object.get("details")) {
        return None;
    }
    let title = collapse_ws(object.get("title").and_then(Value::as_str).unwrap_or(""));
    let content = collapse_ws(object.get("content").and_then(Value::as_str).unwrap_or(""));
    if title.is_empty() && content.is_empty() {
        return None;
    }
    Some(RecallItem {
        id: object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        kind,
        title,
        content,
        priority,
    })
}

/// Renders the bounded recall block: rules, constraints, decisions, fixes and
/// gotchas (in that order), current + team only, deduped by id, capped by count
/// and characters. Empty when there is nothing durable to inject.
fn render_recall(
    session: &Value,
    limit: Option<usize>,
    max_chars: Option<usize>,
    visibility: Option<SessionVisibility>,
) -> String {
    let visibility = visibility.unwrap_or(SessionVisibility::Team);
    let limit = limit
        .unwrap_or(DEFAULT_RECALL_LIMIT)
        .clamp(1, MAX_RECALL_LIMIT);
    let max_chars = max_chars
        .unwrap_or(DEFAULT_RECALL_MAX_CHARS)
        .clamp(MIN_RECALL_MAX_CHARS, MAX_RECALL_MAX_CHARS);

    let mut items: Vec<RecallItem> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for key in ["rules", "decisions", "recent_failures", "top_memories"] {
        let Some(rows) = session.get(key).and_then(Value::as_array) else {
            continue;
        };
        for row in rows {
            let Some(item) = recall_item(row, visibility) else {
                continue;
            };
            let dedupe_key = if item.id.is_empty() {
                format!("{}|{}|{}", item.kind, item.title, item.content)
            } else {
                item.id.clone()
            };
            if seen.insert(dedupe_key) {
                items.push(item);
            }
        }
    }
    if items.is_empty() {
        return String::new();
    }
    // Stable: server relevance order is preserved inside each kind.
    items.sort_by_key(|item| item.priority);
    items.truncate(limit);

    let header = if visibility == SessionVisibility::Team {
        "Ibis recall (current team memory; call load_session_context once for full context):"
    } else {
        "Ibis recall (current memory; call load_session_context once for full context):"
    };
    if header.chars().count() > max_chars {
        return truncate_chars(header, max_chars);
    }
    let mut out = header.to_string();
    for (index, item) in items.iter().enumerate() {
        let line = truncate_chars(&item.line(), MAX_RECALL_ITEM_CHARS);
        let needed = out.chars().count() + 1 + line.chars().count();
        if needed > max_chars {
            if index == 0 {
                let remaining = max_chars.saturating_sub(out.chars().count() + 1);
                if remaining > 0 {
                    out.push('\n');
                    out.push_str(&truncate_chars(&line, remaining));
                }
            }
            break;
        }
        out.push('\n');
        out.push_str(&line);
    }
    out
}

fn write_stdout(text: &str) {
    use std::io::Write as _;
    let _ = std::io::stdout().lock().write_all(text.as_bytes());
}

fn write_stdout_line(text: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stdout().lock(), "{text}");
}

fn write_stderr_line(text: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{text}");
}

fn run_memory_project<F>(options: ProjectOptions, caller: F) -> Result<(), CliError>
where
    F: FnOnce(ToolCallPayload) -> Result<String, CliError>,
{
    let resolved = options.resolve().map_err(project_cli_error)?;
    let export = caller(project_export_payload(&resolved.project))?;
    let branch = options
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|branch| !branch.is_empty());
    let plan = memory_project::plan(&resolved, branch, &export).map_err(project_cli_error)?;

    if options.dry_run {
        write_stderr_line(&format!("ibis memory project: {}", resolved.path.display()));
        write_stdout(&plan.block);
        return Ok(());
    }
    if options.check {
        if plan.existing.is_none() {
            return Err(CliError::CheckFailed {
                message: format!(
                    "{} is missing an ibis memory block",
                    resolved.path.display()
                ),
            });
        }
        if plan.merged.changed {
            let message = if plan
                .existing
                .as_deref()
                .is_some_and(|text| !text.contains(memory_project::BEGIN_MARKER))
            {
                format!(
                    "{} does not contain an ibis memory block",
                    resolved.path.display()
                )
            } else {
                let mut hint = format!(
                    "ibis memory project --target {} --project {} --path \"{}\"",
                    options.target.cli_name(),
                    resolved.project,
                    resolved.path.display()
                );
                if let Some(branch) = branch {
                    hint.push_str(&format!(" --branch {branch}"));
                }
                format!("{} is stale; run `{hint}`", resolved.path.display())
            };
            return Err(CliError::CheckFailed { message });
        }
        write_stdout_line(&format!("{} is up to date", resolved.path.display()));
        return Ok(());
    }

    let outcome = memory_project::write_atomic(&resolved.path, &plan.merged.content)
        .map_err(project_cli_error)?;
    for warning in outcome.warnings {
        write_stderr_line(&format!("warning: {warning}"));
    }
    write_stdout_line(&format!("Updated {}", resolved.path.display()));
    Ok(())
}

/// Dispatch terminal subcommands to MCP tools.
///
/// `args` are the arguments **after the program name** ('s
/// `cli.ExecuteCLI(os.Args[1:])`); the clap parser
/// is fed a synthetic argv[0].
///
/// - Empty args print the CLI help and return `Ok()` (`PrintCLIHelp,
///   exit 0).
/// - clap parse failures (unknown flag/subcommand, `--help`) print to stderr
///   and exit the process with code 2, mirroring the `flag.ExitOnError`.
/// - Validation failures return [`CliError::Usage`] with the message text.
/// - Otherwise the built payload is handed to `caller` (the swappable
///   `callServerTool` var); the returned text is printed to stdout so every
///   existing command keeps its byte-for-byte output.
pub fn execute_cli<I, T, F>(args: I, caller: F) -> Result<(), CliError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    F: FnOnce(ToolCallPayload) -> Result<String, CliError>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if args.is_empty() {
        let _ = Cli::command().print_help();
        return Ok(());
    }
    // clap exits the process on parse errors/help like the flag.ExitOnError.
    let cli = Cli::parse_from(std::iter::once(OsString::from("ibis")).chain(args));
    match cli.command {
        Command::Memory {
            action:
                MemoryAction::Project {
                    target,
                    project,
                    path,
                    branch,
                    check,
                    dry_run,
                },
        } => {
            let target = ProjectTarget::parse(&target).ok_or_else(|| CliError::CheckUsage {
                message: format!("unknown --target '{target}'; use agents-md or claude-md"),
            })?;
            if check && dry_run {
                return Err(CliError::CheckUsage {
                    message: "--check and --dry-run cannot be combined".to_string(),
                });
            }
            run_memory_project(
                ProjectOptions {
                    target,
                    project,
                    path,
                    branch,
                    check,
                    dry_run,
                },
                caller,
            )
        }
        Command::Memory {
            action:
                MemoryAction::Session {
                    project,
                    branch,
                    workspace,
                    hook_payload,
                    limit,
                    max_chars,
                    visibility,
                    format,
                },
        } => {
            let format = format.unwrap_or(SessionFormat::Json);
            if format == SessionFormat::Json
                && (limit.is_some() || max_chars.is_some() || visibility.is_some())
            {
                return Err(CliError::Usage(
                    "Error: --limit, --max-chars and --visibility require --format text or cursor."
                        .to_string(),
                ));
            }
            let request = resolve_session_request(project, branch, workspace, hook_payload);
            use_session_workspace(&request, hook_payload);
            let payload = load_session_payload(&request);
            if format == SessionFormat::Json {
                let text = caller(payload)?;
                write_stdout(&text);
                return Ok(());
            }
            run_session_recall(payload, format, limit, max_chars, visibility, caller)
        }
        Command::Hook {
            harness,
            project,
            session_id,
        } => {
            run_hook(&harness, project.as_deref(), session_id.as_deref(), caller);
            // Hook stdout is parsed by the harness as its own decision JSON.
            // `{}` is the universal no-op; capture errors already went to
            // stderr and never fail the agent.
            write_stdout_line("{}");
            Ok(())
        }
        command => {
            let payload = command.tool_call()?;
            let text = caller(payload)?;
            // Ignore broken-pipe errors: `ibis ask … | head` must not panic.
            write_stdout(&text);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Run the dispatcher with a capturing caller (the swapped
    /// `callServerTool` test double).
    fn dispatch(args: &[&str]) -> Result<ToolCallPayload, CliError> {
        let captured: RefCell<Option<ToolCallPayload>> = RefCell::new(None);
        let result = execute_cli(args.iter().copied(), |payload| {
            *captured.borrow_mut() = Some(payload);
            Ok(String::new())
        });
        result.map(|()| captured.into_inner().expect("caller ran"))
    }

    fn dispatch_with_export(args: &[&str], export: &str) -> Result<(), CliError> {
        execute_cli(args.iter().copied(), |_payload| Ok(export.to_string()))
    }

    fn payload_of(args: &[&str]) -> ToolCallPayload {
        dispatch(args).expect("dispatch ok")
    }

    fn arg<'a>(payload: &'a ToolCallPayload, key: &str) -> &'a Value {
        payload
            .arguments
            .get(key)
            .unwrap_or_else(|| panic!("missing argument key {key}"))
    }

    fn expect_str(payload: &ToolCallPayload, key: &str, want: &str) {
        assert_eq!(arg(payload, key), &json!(want), "key {key}");
    }

    fn expect_num(payload: &ToolCallPayload, key: &str, want: f64) {
        assert_eq!(arg(payload, key), &json!(want), "key {key}");
    }

    /// TestExecuteCLI_Subcommands — the full table
    #[test]
    fn execute_cli_subcommands() {
        // ask subcommand
        let p = payload_of(&["ask", "--branch", "main", "How to query DB?"]);
        assert_eq!(p.name, "ask_project");
        expect_str(&p, "query", "How to query DB?");
        expect_str(&p, "branch_or_commit", "main");

        // ingest code subcommand
        let p = payload_of(&["ingest", "code", "--path", "/src"]);
        assert_eq!(p.name, "ingest_code");
        expect_str(&p, "path", "/src");

        // ingest git subcommand
        let p = payload_of(&[
            "ingest",
            "git",
            "--name",
            "MyProj",
            "--url",
            "http://github.com",
            "--branch",
            "develop",
            "--commit",
            "abc",
        ]);
        assert_eq!(p.name, "init_project");
        expect_str(&p, "project_name", "MyProj");
        expect_str(&p, "origin_url", "http://github.com");
        expect_str(&p, "branch", "develop");
        expect_str(&p, "commit", "abc");

        // ticket search subcommand
        let p = payload_of(&[
            "ticket",
            "search",
            "--provider",
            "jira",
            "--query",
            "bug",
            "--project",
            "PRJ",
            "--status",
            "open",
            "--limit",
            "10",
        ]);
        assert_eq!(p.name, "ticket_search");
        expect_str(&p, "provider", "jira");
        expect_str(&p, "query", "bug");
        expect_str(&p, "project_key", "PRJ");
        expect_str(&p, "status", "open");
        expect_num(&p, "limit", 10.0);

        // pr create subcommand
        let p = payload_of(&[
            "pr",
            "create",
            "--provider",
            "azure_devops",
            "--source",
            "feat/x",
            "--target",
            "main",
            "--title",
            "Add X",
        ]);
        assert_eq!(p.name, "repo_pr_create");
        expect_str(&p, "provider", "azure_devops");
        expect_str(&p, "source_branch", "feat/x");
        expect_str(&p, "target_branch", "main");
        expect_str(&p, "title", "Add X");

        // logs analyze subcommand
        let p = payload_of(&[
            "logs",
            "analyze",
            "--project",
            "App",
            "--text",
            "Error occurred",
        ]);
        assert_eq!(p.name, "analyze_logs");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "log_text", "Error occurred");

        // credentials add subcommand
        let p = payload_of(&[
            "credentials",
            "add",
            "--target",
            "github.com",
            "--token",
            "secret",
        ]);
        assert_eq!(p.name, "git_configure_credentials");
        expect_str(&p, "target", "github.com");
        expect_str(&p, "token", "secret");
        expect_str(&p, "provider", "generic");
        expect_str(&p, "auth_type", "token");

        // memory add subcommand (legacy tool)
        let p = payload_of(&[
            "memory",
            "add",
            "--project",
            "App",
            "--text",
            "Use Postgres 16",
        ]);
        assert_eq!(p.name, "provide_collaborative_memory");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "memory_text", "Use Postgres 16");

        // memory add-typed subcommand (confidence 0 is explicitly set)
        let p = payload_of(&[
            "memory",
            "add",
            "--project",
            "App",
            "--text",
            "Use typed memory",
            "--kind",
            "decision",
            "--title",
            "Decision",
            "--tags",
            "a,b",
            "--confidence",
            "0",
        ]);
        assert_eq!(p.name, "memory_add");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "content", "Use typed memory");
        expect_str(&p, "kind", "decision");
        expect_str(&p, "title", "Decision");
        expect_str(&p, "tags", "a,b");
        expect_num(&p, "confidence", 0.0);

        // memory add visibility without kind uses typed tool
        let p = payload_of(&[
            "memory",
            "add",
            "--project",
            "App",
            "--text",
            "Private note",
            "--visibility",
            "personal",
        ]);
        assert_eq!(p.name, "memory_add");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "content", "Private note");
        expect_str(&p, "kind", "fact");
        expect_str(&p, "visibility", "personal");

        // memory search subcommand
        let p = payload_of(&[
            "memory",
            "search",
            "--project",
            "App",
            "--kind",
            "rule",
            "query text",
        ]);
        assert_eq!(p.name, "memory_search");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "kind", "rule");
        expect_str(&p, "query", "query text");

        // memory search trailing flags after query
        let p = payload_of(&[
            "memory",
            "search",
            "query text",
            "--project",
            "App",
            "--kind",
            "rule",
        ]);
        assert_eq!(p.name, "memory_search");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "kind", "rule");
        expect_str(&p, "query", "query text");

        // memory expand subcommand
        let p = payload_of(&["memory", "expand", "memory:one", "--depth", "2"]);
        assert_eq!(p.name, "memory_expand");
        expect_str(&p, "id", "memory:one");
        expect_num(&p, "depth", 2.0);

        // memory update subcommand
        let p = payload_of(&["memory", "update", "memory:one", "--status", "archived"]);
        assert_eq!(p.name, "memory_update");
        expect_str(&p, "id", "memory:one");
        expect_str(&p, "status", "archived");

        // memory delete subcommand
        let p = payload_of(&["memory", "delete", "memory:one", "--hard"]);
        assert_eq!(p.name, "memory_delete");
        expect_str(&p, "id", "memory:one");
        assert_eq!(arg(&p, "hard"), &json!(true));

        // memory history subcommand
        let p = payload_of(&["memory", "history", "memory:one", "--depth", "3"]);
        assert_eq!(p.name, "memory_history");
        expect_str(&p, "id", "memory:one");
        expect_num(&p, "depth", 3.0);

        // memory rule subcommand
        let p = payload_of(&[
            "memory",
            "rule",
            "--project",
            "App",
            "--title",
            "Title",
            "--content",
            "Body",
        ]);
        assert_eq!(p.name, "store_rule");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "title", "Title");
        expect_str(&p, "content", "Body");

        // memory rules subcommand
        let p = payload_of(&["memory", "rules", "--project", "App"]);
        assert_eq!(p.name, "get_rules");
        expect_str(&p, "project_name", "App");

        // memory state set subcommand
        let p = payload_of(&[
            "memory",
            "state",
            "set",
            "--project",
            "App",
            "--content",
            "Working on X",
        ]);
        assert_eq!(p.name, "set_working_state");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "content", "Working on X");

        // memory state get subcommand
        let p = payload_of(&["memory", "state", "get", "--project", "App"]);
        assert_eq!(p.name, "get_working_state");
        expect_str(&p, "project_name", "App");

        // memory failures subcommand
        let p = payload_of(&["memory", "failures", "--project", "App", "--since", "7d"]);
        assert_eq!(p.name, "recent_failures");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "since", "7d");

        // memory why subcommand
        let p = payload_of(&["memory", "why", "--file", "main.go"]);
        assert_eq!(p.name, "why_changed");
        expect_str(&p, "file_path", "main.go");

        // memory session subcommand
        let p = payload_of(&["memory", "session", "--project", "App"]);
        assert_eq!(p.name, "load_session_context");
        expect_str(&p, "project_name", "App");

        // memory review subcommand (WQ-12 T1.3)
        let p = payload_of(&["memory", "review", "list", "--project", "App"]);
        assert_eq!(p.name, "memory_review");
        expect_str(&p, "action", "list");
        expect_str(&p, "project_name", "App");
        let p = payload_of(&[
            "memory",
            "review",
            "accept",
            "memory:one",
            "--note",
            "checked",
        ]);
        assert_eq!(p.name, "memory_review");
        expect_str(&p, "action", "accept");
        expect_str(&p, "id", "memory:one");
        expect_str(&p, "note", "checked");

        // memory promote subcommand (WQ-12 T1.3)
        let p = payload_of(&[
            "memory",
            "promote",
            "memory:one",
            "--confidence",
            "0.8",
            "--reason",
            "explicit statement",
        ]);
        assert_eq!(p.name, "memory_promote");
        expect_str(&p, "id", "memory:one");
        expect_str(&p, "reason", "explicit statement");
        assert_eq!(arg(&p, "confidence"), &json!(0.8));

        // memory capture subcommand
        let p = payload_of(&[
            "memory",
            "capture",
            "--project",
            "App",
            "The wizard crashes on empty input.",
        ]);
        assert_eq!(p.name, "capture_observation");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "text", "The wizard crashes on empty input.");

        // memory capture trailing flags after text
        let p = payload_of(&[
            "memory",
            "capture",
            "The wizard crashes on empty input.",
            "--project",
            "App",
            "--source",
            "user",
        ]);
        assert_eq!(p.name, "capture_observation");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "text", "The wizard crashes on empty input.");
        expect_str(&p, "source", "user");

        // memory capture --transcript routes to the dedicated session tool.
        let dir = tempfile::tempdir().expect("tempdir");
        let transcript = dir.path().join("session.jsonl");
        std::fs::write(
            &transcript,
            "{\"type\":\"session\",\"session_id\":\"s\",\"harness\":\"synthetic\"}\n\
             {\"type\":\"end\",\"completed\":true}\n",
        )
        .expect("write transcript");
        let p = payload_of(&[
            "memory",
            "capture",
            "--transcript",
            transcript.to_str().expect("utf8 path"),
            "--harness",
            "synthetic",
            "--session-id",
            "s",
            "--project",
            "App",
            "--turn-id",
            "2",
        ]);
        assert_eq!(p.name, "capture_session_delta");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "harness", "synthetic");
        expect_str(&p, "session_id", "s");
        expect_str(&p, "turn_id", "2");
        assert!(arg(&p, "transcript")
            .as_str()
            .expect("transcript string")
            .contains("\"type\":\"session\""));

        // memory share subcommand
        let p = payload_of(&["memory", "share", "memory:one", "team"]);
        assert_eq!(p.name, "memory_share");
        expect_str(&p, "id", "memory:one");
        expect_str(&p, "visibility", "team");

        // outcome add subcommand
        let p = payload_of(&[
            "outcome",
            "add",
            "--project",
            "App",
            "--question",
            "Why?",
            "--outcome",
            "Because",
            "--sources",
            "doc1",
        ]);
        assert_eq!(p.name, "save_reasoning_outcome");
        expect_str(&p, "project_name", "App");
        expect_str(&p, "question", "Why?");
        expect_str(&p, "outcome_text", "Because");
        expect_str(&p, "useful_sources", "doc1");

        // optimize subcommand
        let p = payload_of(&["optimize", "--iterations", "5"]);
        assert_eq!(p.name, "optimize_knowledge");
        expect_num(&p, "iterations", 5.0);
    }

    /// ticket actions not covered by the original table, pinned for arg mapping.
    #[test]
    fn ticket_remaining_actions() {
        let p = payload_of(&[
            "ticket",
            "my-issues",
            "--provider",
            "redmine",
            "--project",
            "PRJ",
        ]);
        assert_eq!(p.name, "ticket_search_my");
        expect_str(&p, "provider", "redmine");
        expect_str(&p, "project_key", "PRJ");

        let p = payload_of(&[
            "ticket",
            "get",
            "123",
            "--provider",
            "jira",
            "--project",
            "PRJ",
        ]);
        assert_eq!(p.name, "ticket_get");
        expect_str(&p, "id", "123");

        // Flags may precede the positional ID (L-A04): 's
        // `subArgs[0]` handling mis-parsed this as id="--provider".
        let p = payload_of(&["ticket", "get", "--provider", "jira", "123"]);
        assert_eq!(p.name, "ticket_get");
        expect_str(&p, "id", "123");
        expect_str(&p, "provider", "jira");

        let p = payload_of(&[
            "ticket",
            "create",
            "--provider",
            "redmine",
            "--project",
            "PRJ",
            "--title",
            "T",
            "--desc",
            "D",
            "--priority",
            "High",
        ]);
        assert_eq!(p.name, "ticket_create");
        expect_str(&p, "project_key", "PRJ");
        expect_str(&p, "title", "T");
        expect_str(&p, "description", "D");
        expect_str(&p, "priority", "High");

        let p = payload_of(&[
            "ticket",
            "update",
            "9",
            "--notes",
            "n",
            "--status",
            "open",
            "--assignee",
            "me",
        ]);
        assert_eq!(p.name, "ticket_update");
        expect_str(&p, "id", "9");
        expect_str(&p, "notes", "n");
        expect_str(&p, "status", "open");
        expect_str(&p, "assignee", "me");

        let p = payload_of(&["ticket", "comment", "7", "hello", "--provider", "jira"]);
        assert_eq!(p.name, "ticket_add_comment");
        expect_str(&p, "id", "7");
        expect_str(&p, "comment", "hello");
        expect_str(&p, "provider", "jira");

        let p = payload_of(&["ticket", "assign", "7", "me"]);
        assert_eq!(p.name, "ticket_assign");
        expect_str(&p, "id", "7");
        expect_str(&p, "assignee", "me");

        let p = payload_of(&["ticket", "transition", "7", "resolve"]);
        assert_eq!(p.name, "ticket_transition");
        expect_str(&p, "id", "7");
        expect_str(&p, "transition", "resolve");

        for (action, tool) in [
            ("resolve", "ticket_mark_resolved"),
            ("close", "ticket_mark_closed"),
            ("reopen", "ticket_reopen"),
        ] {
            let p = payload_of(&["ticket", action, "7", "--notes", "done"]);
            assert_eq!(p.name, tool);
            expect_str(&p, "id", "7");
            expect_str(&p, "notes", "done");
        }

        let p = payload_of(&["ticket", "list-statuses", "--project", "PRJ"]);
        assert_eq!(p.name, "ticket_list_statuses");
        expect_str(&p, "project_key", "PRJ");

        let p = payload_of(&["ticket", "list-projects", "--provider", "redmine"]);
        assert_eq!(p.name, "ticket_list_projects");
        expect_str(&p, "provider", "redmine");
    }

    /// Scenario: always sent `limit` for ticket search, even untouched (default 20).
    #[test]
    fn ticket_search_limit_default_is_always_sent() {
        let p = payload_of(&["ticket", "search"]);
        expect_num(&p, "limit", 20.0);
    }

    /// pr complete sends stringified booleans (server declares string args).
    #[test]
    fn pr_complete_flags_are_string_true() {
        let p = payload_of(&[
            "pr",
            "complete",
            "42",
            "--provider",
            "azure_devops",
            "--project",
            "P",
            "--repo",
            "R",
            "--delete-branch",
            "--squash",
        ]);
        assert_eq!(p.name, "repo_pr_complete");
        expect_str(&p, "pr_id", "42");
        expect_str(&p, "provider", "azure_devops");
        expect_str(&p, "project_name", "P");
        expect_str(&p, "repository", "R");
        assert_eq!(arg(&p, "delete_source_branch"), &json!("true"));
        assert_eq!(arg(&p, "squash"), &json!("true"));
    }

    /// logs analyze --file maps to log_file.
    #[test]
    fn logs_analyze_file_arg() {
        let p = payload_of(&[
            "logs",
            "analyze",
            "--project",
            "App",
            "--file",
            "uploaded.log",
            "--text",
            "boom",
        ]);
        expect_str(&p, "log_file", "uploaded.log");
    }

    /// L-A01: ssh auth requires --ssh-key, not a dummy --token.
    #[test]
    fn credentials_add_ssh_uses_ssh_key() {
        let p = payload_of(&[
            "credentials",
            "add",
            "--target",
            "git.internal",
            "--auth-type",
            "ssh",
            "--ssh-key",
            "KEYDATA",
        ]);
        assert_eq!(p.name, "git_configure_credentials");
        expect_str(&p, "target", "git.internal");
        expect_str(&p, "provider", "generic");
        expect_str(&p, "auth_type", "ssh");
        expect_str(&p, "ssh_private_key", "KEYDATA");

        // username and explicit provider map through
        let p = payload_of(&[
            "credentials",
            "add",
            "--target",
            "github.com",
            "--provider",
            "github",
            "--auth-type",
            "basic",
            "--token",
            "pw",
            "--username",
            "me",
        ]);
        expect_str(&p, "provider", "github");
        expect_str(&p, "username", "me");

        // token/basic auth still requires --token
        let err = dispatch(&["credentials", "add", "--target", "github.com"]).unwrap_err();
        assert!(matches!(err, CliError::Usage(ref m) if m.contains("--token")));

        // ssh auth requires --ssh-key
        let err = dispatch(&[
            "credentials",
            "add",
            "--target",
            "git.internal",
            "--auth-type",
            "ssh",
        ])
        .unwrap_err();
        assert!(matches!(err, CliError::Usage(ref m) if m.contains("--ssh-key")));
    }

    /// the exact validation messages.
    #[test]
    fn validation_messages_match_reference() {
        let cases: &[(&[&str], &str)] = &[
            (&["ask"], "Error: provide a question."),
            (
                &["ingest", "git", "--name", "n", "--url", "u"],
                "Error: --name, --url, and --branch are required for Git ingest.",
            ),
            (
                &["ticket", "create", "--project", "P"],
                "Error: --project and --title are required.",
            ),
            (
                &["logs", "analyze", "--project", "App"],
                "Error: --project and --text are required.",
            ),
            (
                &["memory", "add", "--project", "App"],
                "Error: --project and --text are required.",
            ),
            (
                &["memory", "rule", "--title", "T"],
                "Error: --title and --content are required.",
            ),
            (
                &["memory", "state", "set", "--project", "App"],
                "Error: --content is required.",
            ),
            (
                &["memory", "why", "--file", ""],
                "Error: one of --file, --symbol, or --issue is required.",
            ),
            (
                &["outcome", "add", "--project", "App", "--question", "Q"],
                "Error: --project, --question, and --outcome are required.",
            ),
        ];
        for (args, want) in cases {
            let err = dispatch(args).expect_err("must fail");
            match err {
                CliError::Usage(message) => {
                    assert!(
                        message.starts_with(want),
                        "args {args:?}: message {message:?} should start with {want:?}"
                    );
                }
                other => panic!("args {args:?}: unexpected error {other:?}"),
            }
        }
    }

    /// Positionals required by the length checks.
    #[test]
    fn missing_positionals_fail_with_reference_messages() {
        for args in [
            &["ticket", "get"][..],
            &["ticket", "comment", "7"][..],
            &["pr", "complete"][..],
            &["memory", "expand"][..],
            &["memory", "update"][..],
            &["memory", "delete"][..],
            &["memory", "history"][..],
            &["memory", "share", "id"][..],
        ] {
            assert!(dispatch(args).is_err(), "expected usage error for {args:?}");
        }
        // empty-string ID is still "present" like the len(subArgs) check
        let p = payload_of(&["memory", "delete", ""]);
        expect_str(&p, "id", "");
    }

    /// `memory why` empty-string subjects behave like the == "" checks.
    #[test]
    fn memory_why_empty_strings_are_absent() {
        let err = dispatch(&["memory", "why", "--file", "", "--symbol", ""]).unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
        let p = payload_of(&["memory", "why", "--symbol", "S", "--limit", "3"]);
        expect_str(&p, "symbol_name", "S");
        expect_num(&p, "limit", 3.0);
    }

    /// Trailing `--branch` after the positional question now parses
    /// (L-A05: the flag package silently dropped it).
    #[test]
    fn ask_trailing_branch_parses() {
        let p = payload_of(&["ask", "How to query DB?", "--branch", "main"]);
        expect_str(&p, "query", "How to query DB?");
        expect_str(&p, "branch_or_commit", "main");
    }

    /// dry_run is always sent as a bool, even false
    #[test]
    fn git_store_tools_send_dry_run_bool() {
        let p = payload_of(&["memory", "bootstrap-git-store"]);
        assert_eq!(arg(&p, "dry_run"), &json!(false));
        let p = payload_of(&[
            "memory",
            "bootstrap-git-store",
            "--project",
            "App",
            "--dry-run",
        ]);
        assert_eq!(arg(&p, "dry_run"), &json!(true));
        expect_str(&p, "project_name", "App");
        let p = payload_of(&["memory", "rebuild-git-notes", "--dry-run"]);
        assert_eq!(arg(&p, "dry_run"), &json!(true));
    }

    /// memory update/delete untouched optional flags stay absent.
    #[test]
    fn memory_update_untouched_flags_absent() {
        let p = payload_of(&["memory", "update", "m:1"]);
        assert_eq!(p.name, "memory_update");
        assert!(p.arguments.len() == 1, "only id expected: {p:?}");
        let p = payload_of(&["memory", "delete", "m:1"]);
        assert_eq!(p.arguments.len(), 1, "only id expected: {p:?}");
        let p = payload_of(&["memory", "expand", "m:1"]);
        assert_eq!(p.arguments.len(), 1, "only id expected: {p:?}");
        let p = payload_of(&["memory", "search", "q"]);
        assert_eq!(p.arguments.len(), 1, "only query expected: {p:?}");
    }

    #[test]
    fn project_payload_is_export_json() {
        let p = project_export_payload("proj");
        assert_eq!(p.name, "memory_export");
        expect_str(&p, "project_name", "proj");
        expect_str(&p, "status", "current");
        expect_str(&p, "visibility", "team");
        expect_str(&p, "format", "json");
        assert!(p.arguments.get("kind").is_none());
    }

    #[test]
    fn project_dry_run_does_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        let export = r#"{"count":0,"items":[]}"#;
        dispatch_with_export(
            &[
                "memory",
                "project",
                "--target",
                "agents-md",
                "--project",
                "proj",
                "--path",
                path.to_str().unwrap(),
                "--dry-run",
            ],
            export,
        )
        .unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn project_writes_and_check_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        let path_arg = path.to_str().unwrap().to_string();
        let mut args = vec![
            "memory",
            "project",
            "--target",
            "agents-md",
            "--project",
            "proj",
            "--path",
            path_arg.as_str(),
        ];
        let export = r#"{"count":1,"items":[{"id":"1","kind":"rule","title":"Rule","content":"body","confidence":1.0,"branch":""}]}"#;
        dispatch_with_export(&args, export).unwrap();
        assert!(path.exists());

        args.push("--check");
        dispatch_with_export(&args, export).unwrap();

        let stale = r#"{"count":2,"items":[{"id":"1","kind":"rule","title":"Rule","content":"body","confidence":1.0,"branch":""},{"id":"2","kind":"rule","title":"Second","content":"b","confidence":1.0,"branch":""}]}"#;
        let before = std::fs::read(&path).unwrap();
        let err = dispatch_with_export(&args, stale).unwrap_err();
        assert!(matches!(err, CliError::CheckFailed { .. }));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "--check must not write"
        );

        let missing = dir.path().join("CLAUDE.md");
        let missing_arg = missing.to_str().unwrap().to_string();
        let err = dispatch_with_export(
            &[
                "memory",
                "project",
                "--target",
                "claude-md",
                "--project",
                "proj",
                "--path",
                missing_arg.as_str(),
                "--check",
            ],
            export,
        )
        .unwrap_err();
        assert!(matches!(err, CliError::CheckFailed { .. }));
    }

    #[test]
    fn project_check_parse_error_is_exit_2() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        std::fs::write(&path, "<!-- ibis:begin memory -->\n").unwrap();
        let err = dispatch_with_export(
            &[
                "memory",
                "project",
                "--target",
                "agents-md",
                "--project",
                "proj",
                "--path",
                path.to_str().unwrap(),
                "--check",
            ],
            r#"{"count":0,"items":[]}"#,
        )
        .unwrap_err();
        assert!(matches!(err, CliError::CheckUsage { .. }));
    }

    #[test]
    fn project_usage_errors_are_exit_2() {
        let err = dispatch_with_export(
            &[
                "memory",
                "project",
                "--target",
                "bogus",
                "--project",
                "proj",
            ],
            "{}",
        )
        .unwrap_err();
        assert!(matches!(err, CliError::CheckUsage { .. }));
        let err = dispatch_with_export(
            &[
                "memory",
                "project",
                "--target",
                "agents-md",
                "--project",
                "proj",
                "--check",
                "--dry-run",
            ],
            "{}",
        )
        .unwrap_err();
        assert!(matches!(err, CliError::CheckUsage { .. }));
    }

    #[test]
    fn project_branch_filter_through_dispatcher() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        let export = r#"{"count":2,"items":[
            {"id":"1","kind":"rule","title":"Main rule","content":"m","confidence":1.0,"branch":"main"},
            {"id":"2","kind":"rule","title":"Dev rule","content":"d","confidence":1.0,"branch":"dev"}
        ]}"#;
        dispatch_with_export(
            &[
                "memory",
                "project",
                "--target",
                "agents-md",
                "--project",
                "proj",
                "--path",
                path.to_str().unwrap(),
                "--branch",
                "MAIN",
            ],
            export,
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("Main rule"));
        assert!(!content.contains("Dev rule"));
    }

    #[test]
    fn empty_branch_flag_is_treated_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        let export = r#"{"count":2,"items":[
            {"id":"1","kind":"rule","title":"Main rule","content":"m","confidence":1.0,"branch":"main"},
            {"id":"2","kind":"rule","title":"Dev rule","content":"d","confidence":1.0,"branch":"dev"}
        ]}"#;
        dispatch_with_export(
            &[
                "memory",
                "project",
                "--target",
                "agents-md",
                "--project",
                "proj",
                "--path",
                path.to_str().unwrap(),
                "--branch",
                "",
            ],
            export,
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("Main rule"));
        assert!(content.contains("Dev rule"));
    }

    #[test]
    fn hook_tail_drops_the_partial_first_line() {
        assert_eq!(
            tail_after_first_newline(b"partial line\n{\"type\":\"user\"}\n"),
            "{\"type\":\"user\"}\n"
        );
        assert_eq!(tail_after_first_newline(b"no newline"), "no newline");
    }

    #[test]
    fn hook_payload_maps_every_harness_shape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let transcript = dir.path().join("transcript.jsonl");
        std::fs::write(
            &transcript,
            "{\"role\":\"user\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .expect("write transcript");
        let path = transcript.to_str().expect("utf8 path");

        let cursor = json!({
            "hook_event_name": "stop",
            "conversation_id": "conv-1",
            "generation_id": "gen-1",
            "transcript_path": path,
            "status": "completed"
        });
        let payload = hook_capture_payload("cursor", &cursor, Some("App"), None, None)
            .expect("cursor payload")
            .expect("cursor transcript");
        assert_eq!(payload.name, "capture_session_delta");
        assert_eq!(payload.arguments["harness"], "cursor");
        assert_eq!(payload.arguments["session_id"], "conv-1");
        assert_eq!(payload.arguments["turn_id"], "gen-1");
        assert_eq!(payload.arguments["project_name"], "App");
        assert_eq!(payload.arguments["completed"], true);

        let copilot = json!({
            "sessionId": "sess-1",
            "timestamp": 1771480085412i64,
            "transcriptPath": path,
            "stopReason": "end_turn"
        });
        let payload = hook_capture_payload("copilot", &copilot, None, None, None)
            .expect("copilot payload")
            .expect("copilot transcript");
        assert_eq!(payload.arguments["session_id"], "sess-1");
        assert_eq!(payload.arguments["completed"], true);

        let claude = json!({
            "session_id": "claude-1",
            "transcript_path": path,
            "hook_event_name": "Stop"
        });
        let payload = hook_capture_payload("claude-code", &claude, None, Some("override"), None)
            .expect("claude payload")
            .expect("claude transcript");
        assert_eq!(payload.arguments["session_id"], "override");
        assert_eq!(payload.arguments["harness"], "claude-code");

        let opencode = json!({
            "session_id": "ses-1",
            "transcript": {"info": {"id": "ses-1"}, "messages": []}
        });
        let payload = hook_capture_payload("opencode", &opencode, None, None, None)
            .expect("opencode payload")
            .expect("opencode transcript");
        assert!(payload.arguments["transcript"]
            .as_str()
            .expect("inline transcript")
            .contains("\"messages\":[]"));

        assert!(
            hook_capture_payload("cursor", &json!({"session_id": "s"}), None, None, None)
                .expect("no transcript")
                .is_none()
        );
    }

    #[test]
    fn hook_payload_marks_aborted_turns() {
        let event = json!({
            "session_id": "s",
            "transcript": {"role": "user", "message": {"content": "hi"}},
            "status": "aborted"
        });
        let payload = hook_capture_payload("cursor", &event, None, None, None)
            .expect("payload")
            .expect("transcript");
        assert_eq!(payload.arguments["completed"], false);
    }

    fn git_available() -> bool {
        ProcessCommand::new("git")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    fn git_run(dir: &Path, args: &[&str]) -> bool {
        ProcessCommand::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    /// Initializes a scratch repo with one commit. Returns false when git is
    /// unavailable (the test then skips).
    fn init_scratch_repo(dir: &Path) -> bool {
        if !git_available() {
            return false;
        }
        if !git_run(dir, &["init", "-q"]) {
            return false;
        }
        git_run(dir, &["config", "user.email", "capture@example.com"]);
        git_run(dir, &["config", "user.name", "Capture Test"]);
        std::fs::write(dir.join("a.txt"), "one\n").expect("write a.txt");
        git_run(dir, &["add", "a.txt"]);
        git_run(
            dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
        )
    }

    fn unique_session() -> String {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        format!("t11-{}-{stamp}", std::process::id())
    }

    /// Commit with a deterministic author/committer date so the F4
    /// `git log --since` window is stable across machines.
    fn git_run_at(dir: &Path, args: &[&str], date: &str) -> bool {
        ProcessCommand::new("git")
            .current_dir(dir)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .args(args)
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    /// Initializes a scratch repo whose first commit predates the session
    /// start (F4). Returns false when git is unavailable (the test skips).
    fn init_scratch_repo_at(dir: &Path, date: &str) -> bool {
        if !git_available() {
            return false;
        }
        if !git_run(dir, &["init", "-q"]) {
            return false;
        }
        git_run(dir, &["config", "user.email", "capture@example.com"]);
        git_run(dir, &["config", "user.name", "Capture Test"]);
        std::fs::write(dir.join("a.txt"), "one\n").expect("write a.txt");
        git_run(dir, &["add", "a.txt"]);
        git_run_at(
            dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
            date,
        )
    }

    /// Overwrites the transcript mtime (the stop time, T2 in the F4 test).
    fn set_mtime(path: &Path, at: SystemTime) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open transcript for mtime");
        file.set_modified(at).expect("set transcript mtime");
    }

    fn unix_seconds(at: SystemTime) -> u64 {
        at.duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    #[test]
    fn repo_snapshot_is_bounded_deterministic_and_fail_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        if !init_scratch_repo(dir.path()) {
            return;
        }
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").expect("modify a.txt");
        std::fs::write(dir.path().join("b.txt"), "new\n").expect("untracked b.txt");
        let session = unique_session();
        let first = collect_repo_snapshot(dir.path(), &session, None);
        assert!(first.available, "{}", first.note);
        assert_eq!(first.coverage, "git");
        assert!(!first.head.is_empty());
        assert!(!first.branch.is_empty());
        assert!(first.dirty);
        assert!(first.files.iter().any(|file| file.ends_with("a.txt")));
        assert!(first.files.iter().any(|file| file.ends_with("b.txt")));
        assert!(first.paths.iter().any(|path| path == "a.txt"));
        assert!(first.paths.iter().any(|path| path == "b.txt"));
        assert!(first.diff_stat.contains("a.txt"), "{}", first.diff_stat);
        assert!(first.commits.is_empty(), "no base commit yet");
        let rendered = first.to_json().to_string();
        assert!(rendered.len() <= 4_000, "{}", rendered.len());

        // A second stop with no repo change is byte-identical (idempotency).
        let unchanged = collect_repo_snapshot(dir.path(), &session, None);
        assert_eq!(
            unchanged.to_json(),
            first.to_json(),
            "a no-change snapshot must be stable"
        );

        // The first capture stored the session base; a new commit is visible
        // on the second capture.
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").expect("modify");
        git_run(dir.path(), &["add", "a.txt"]);
        assert!(git_run(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "second commit"
            ]
        ));
        let second = collect_repo_snapshot(dir.path(), &session, None);
        assert_eq!(second.base_head, first.head);
        assert!(
            second
                .commits
                .iter()
                .any(|commit| commit.contains("second commit")),
            "{:?}",
            second.commits
        );

        let outside = tempfile::tempdir().expect("tempdir");
        let missing = collect_repo_snapshot(outside.path(), "s", None);
        assert!(!missing.available);
        assert_eq!(missing.coverage, "transcript_only");
        assert!(
            missing.note.contains("not a git repository"),
            "{}",
            missing.note
        );
        assert!(missing.to_json().to_string().len() <= 4_000);
    }

    // ---------- F4: first-capture commit attribution ----------

    /// T0: the session start encoded in the transcript (2026-11-20T10:00:00Z).
    const T0_SECS: u64 = 1_795_168_800;
    /// T1: a commit made after the start and before the first stop.
    const T1_SECS: u64 = T0_SECS + 300;
    /// T2: the transcript mtime (the stop), later than the commit.
    const T2_SECS: u64 = T0_SECS + 86_400;

    fn at_secs(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn write_timed_transcript(dir: &Path, session: &str, timed: bool) -> (PathBuf, String) {
        let path = dir.join("session.jsonl");
        let body = if timed {
            format!(
                "{}\n{}\n",
                json!({
                    "type": "session",
                    "session_id": session,
                    "harness": "synthetic",
                    "timestamp": "2026-11-20T10:00:00Z",
                }),
                json!({"type": "end", "completed": true}),
            )
        } else {
            format!(
                "{}\n{}\n",
                json!({"type": "session", "session_id": session, "harness": "synthetic"}),
                json!({"type": "end", "completed": true}),
            )
        };
        std::fs::write(&path, &body).expect("write transcript");
        set_mtime(&path, at_secs(T2_SECS));
        (path, body)
    }

    #[test]
    fn first_capture_attributes_commits_since_the_transcript_start() {
        const { assert!(T0_SECS < T1_SECS && T1_SECS < T2_SECS) };
        let dir = tempfile::tempdir().expect("tempdir");
        // The init commit predates T0; the session commit sits between T0
        // and the stop.
        if !init_scratch_repo_at(dir.path(), "2026-11-20T09:00:00Z") {
            return;
        }
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").expect("modify a.txt");
        git_run(dir.path(), &["add", "a.txt"]);
        assert!(git_run_at(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "session commit",
            ],
            "2026-11-20T10:05:00Z",
        ));
        let session = unique_session();
        let (path, raw) = write_timed_transcript(dir.path(), &session, true);

        let since = transcript_session_start(
            Some(&raw),
            "synthetic",
            Some(path.to_str().expect("utf8 path")),
        );
        assert_eq!(since.map(unix_seconds), Some(T0_SECS), "session start");

        let snapshot = collect_repo_snapshot(dir.path(), &session, since);
        assert!(snapshot.available, "{}", snapshot.note);
        assert!(
            snapshot
                .commits
                .iter()
                .any(|commit| commit.contains("session commit")),
            "{:?}",
            snapshot.commits
        );
        assert!(
            !snapshot
                .commits
                .iter()
                .any(|commit| commit.contains("init")),
            "a commit before the session start must not be attributed: {:?}",
            snapshot.commits
        );
        assert_eq!(
            snapshot.base_head, snapshot.head,
            "base pinned at the first stop"
        );
        assert!(snapshot.note.is_empty(), "{}", snapshot.note);

        // The mtime is later than the commit: a timestamp-less transcript
        // still falls back to the mtime and does not attribute it.
        let fallback_session = unique_session();
        let (fallback_path, fallback_raw) =
            write_timed_transcript(dir.path(), &fallback_session, false);
        let fallback_since = transcript_session_start(
            Some(&fallback_raw),
            "synthetic",
            Some(fallback_path.to_str().expect("utf8 path")),
        );
        assert_eq!(
            fallback_since.map(unix_seconds),
            Some(T2_SECS),
            "mtime fallback"
        );
        let fallback = collect_repo_snapshot(dir.path(), &fallback_session, fallback_since);
        assert!(fallback.commits.is_empty(), "{:?}", fallback.commits);

        // Non-git fails open with the existing coverage note.
        let outside = tempfile::tempdir().expect("tempdir");
        let missing = collect_repo_snapshot(outside.path(), "s", Some(at_secs(T0_SECS)));
        assert!(!missing.available);
        assert_eq!(missing.coverage, "transcript_only");
        assert!(
            missing.note.contains("not a git repository"),
            "{}",
            missing.note
        );

        // stdin / no path: no mtime and no transcript => no since (fail open).
        assert_eq!(transcript_session_start(None, "synthetic", None), None);
    }

    #[test]
    fn hook_snapshot_uses_the_transcript_start_not_the_mtime() {
        let dir = tempfile::tempdir().expect("tempdir");
        if !init_scratch_repo_at(dir.path(), "2026-11-20T09:00:00Z") {
            return;
        }
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").expect("modify a.txt");
        git_run(dir.path(), &["add", "a.txt"]);
        assert!(git_run_at(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "hook commit",
            ],
            "2026-11-20T10:05:00Z",
        ));
        let session = unique_session();
        let (path, raw) = write_timed_transcript(dir.path(), &session, true);
        let event = json!({
            "session_id": session,
            "cwd": dir.path().to_str().expect("utf8 dir"),
            "transcript": path.to_str().expect("utf8 path"),
        });

        let snapshot = hook_repo_snapshot(&event, "synthetic", None, Some(&raw));
        assert!(snapshot.available, "{}", snapshot.note);
        assert!(
            snapshot
                .commits
                .iter()
                .any(|commit| commit.contains("hook commit")),
            "{:?}",
            snapshot.commits
        );

        // Without the pre-read transcript the hook only has the path, so the
        // since falls back to the mtime and misses the commit.
        let fallback_session = unique_session();
        let fallback_event = json!({
            "session_id": fallback_session,
            "cwd": dir.path().to_str().expect("utf8 dir"),
            "transcript": path.to_str().expect("utf8 path"),
        });
        let fallback = hook_repo_snapshot(&fallback_event, "synthetic", None, None);
        assert!(fallback.commits.is_empty(), "{:?}", fallback.commits);
    }

    #[test]
    fn memory_capture_transcript_attributes_the_first_session_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        if !init_scratch_repo_at(dir.path(), "2026-11-20T09:00:00Z") {
            return;
        }
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").expect("modify a.txt");
        git_run(dir.path(), &["add", "a.txt"]);
        assert!(git_run_at(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "capture commit",
            ],
            "2026-11-20T10:05:00Z",
        ));
        let session = unique_session();
        let (path, _raw) = write_timed_transcript(dir.path(), &session, true);
        let repo = dir.path().to_str().expect("utf8 repo");
        let p = payload_of(&[
            "memory",
            "capture",
            "--transcript",
            path.to_str().expect("utf8 path"),
            "--harness",
            "synthetic",
            "--session-id",
            &session,
            "--repo",
            repo,
        ]);
        let injected = arg(&p, "transcript").as_str().expect("transcript");
        let state = injected
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|value| value.get("type").and_then(Value::as_str) == Some("repo"))
            .and_then(|value| value.get("state").cloned())
            .expect("injected repo state");
        assert_eq!(state["available"], json!(true));
        assert!(
            state["commits"]
                .as_array()
                .expect("commits array")
                .iter()
                .any(|commit| commit.as_str().unwrap_or("").contains("capture commit")),
            "{state}"
        );
    }

    #[test]
    fn repo_state_is_injected_for_jsonl_and_opencode() {
        let snapshot = RepoSnapshot {
            available: true,
            coverage: "git".to_string(),
            root: "C:/repo".to_string(),
            branch: "main".to_string(),
            head: "abc1234".to_string(),
            base_head: "def5678".to_string(),
            dirty: true,
            files: vec![" M a.txt".to_string()],
            paths: vec!["a.txt".to_string()],
            commits: vec!["abc1234 init".to_string()],
            diff_stat: " a.txt | 2 +-".to_string(),
            truncated: false,
            note: String::new(),
        };
        let jsonl = inject_repo_state("{\"type\":\"session\"}\n", &snapshot).expect("jsonl");
        assert!(jsonl.contains("\"type\":\"repo\""), "{jsonl}");
        assert!(jsonl.contains("\"available\":true"), "{jsonl}");
        let opencode =
            inject_repo_state("{\"info\":{},\"messages\":[]}", &snapshot).expect("opencode");
        let parsed: Value = serde_json::from_str(&opencode).expect("json");
        assert_eq!(parsed["ibis_repo_state"]["branch"], json!("main"));
        assert!(inject_repo_state("plain text, not json", &snapshot).is_none());
    }

    #[test]
    fn capture_transcript_and_digest_include_repo_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        if !init_scratch_repo(dir.path()) {
            return;
        }
        let repo = dir.path().to_str().expect("utf8 repo").to_string();
        let transcript = dir.path().join("session.jsonl");
        std::fs::write(
            &transcript,
            "{\"type\":\"session\",\"session_id\":\"s\",\"harness\":\"synthetic\"}\n\
             {\"type\":\"end\",\"completed\":true}\n",
        )
        .expect("write transcript");
        let p = payload_of(&[
            "memory",
            "capture",
            "--transcript",
            transcript.to_str().expect("utf8 path"),
            "--harness",
            "synthetic",
            "--session-id",
            "sess-repo-test",
            "--repo",
            &repo,
        ]);
        let injected = arg(&p, "transcript").as_str().expect("transcript");
        assert!(injected.contains("\"type\":\"repo\""), "{injected}");
        assert!(injected.contains("\"available\":true"), "{injected}");

        let p = payload_of(&[
            "memory",
            "capture",
            "--digest",
            "SESSION: s\nEVENTS: file_edit",
            "--harness",
            "synthetic",
            "--session-id",
            "sess-repo-test",
            "--repo",
            &repo,
        ]);
        let digest = arg(&p, "digest").as_str().expect("digest");
        assert!(digest.contains("REPO: "), "{digest}");
        assert!(digest.contains("\"available\":true"), "{digest}");
    }

    #[test]
    fn hook_payload_injects_the_repo_snapshot() {
        let snapshot = RepoSnapshot {
            available: true,
            coverage: "git".to_string(),
            root: "C:/repo".to_string(),
            branch: "main".to_string(),
            head: "abc1234".to_string(),
            base_head: String::new(),
            dirty: false,
            files: Vec::new(),
            paths: Vec::new(),
            commits: Vec::new(),
            diff_stat: String::new(),
            truncated: false,
            note: String::new(),
        };
        let event = json!({
            "session_id": "s",
            "transcript": {"role": "user", "message": {"content": "hi"}},
        });
        let payload = hook_capture_payload("cursor", &event, None, None, Some(&snapshot))
            .expect("payload")
            .expect("transcript");
        let transcript = payload.arguments["transcript"]
            .as_str()
            .expect("transcript");
        assert!(transcript.contains("\"type\":\"repo\""), "{transcript}");
        assert!(transcript.contains("\"branch\":\"main\""), "{transcript}");
    }

    // ---------- WQ-12 T1.4: bounded session-start recall ----------

    fn recall_fixture() -> Value {
        json!({
            "working_state": {
                "id": "memory:ws", "kind": "fact", "title": "Personal note",
                "content": "never share", "status": "current", "visibility": "personal"
            },
            "rules": [
                {
                    "id": "memory:rule", "kind": "rule", "title": "Use pnpm",
                    "content": "Never npm in this repo.", "status": "current",
                    "visibility": "team"
                },
                {
                    "id": "memory:pending", "kind": "rule", "title": "Pending rule",
                    "content": "Not reviewed yet.", "status": "current",
                    "visibility": "team", "details": {"review": "pending"}
                },
                {
                    "id": "memory:legacy", "kind": "rule", "title": "Legacy rule",
                    "content": "Rows without visibility are team.", "status": "current"
                }
            ],
            "decisions": [
                {
                    "id": "memory:decision", "kind": "decision", "title": "Use SQLite",
                    "content": "WAL mode for local state.", "status": "current",
                    "visibility": "team"
                },
                {
                    "id": "memory:personal", "kind": "decision", "title": "Personal choice",
                    "content": "Do not share.", "status": "current", "visibility": "personal"
                }
            ],
            "recent_failures": [
                {
                    "id": "memory:fix", "kind": "fix", "title": "Flush WAL",
                    "content": "Call PRAGMA wal_checkpoint.", "status": "current",
                    "visibility": "team"
                },
                {
                    "id": "memory:old", "kind": "fix", "title": "Old fix",
                    "content": "Superseded.", "status": "superseded", "visibility": "team"
                }
            ],
            "top_memories": [
                {
                    "id": "memory:gotcha", "kind": "gotcha", "title": "Windows path",
                    "content": "Backslashes.", "status": "current", "visibility": "team"
                },
                {
                    "id": "memory:rule", "kind": "rule", "title": "Use pnpm",
                    "content": "Never npm in this repo.", "status": "current",
                    "visibility": "team"
                },
                {
                    "id": "memory:obs", "kind": "observation", "title": "Routine",
                    "content": "Read-only noise.", "status": "current", "visibility": "team"
                }
            ]
        })
    }

    #[test]
    fn memory_session_payload_uses_default_filtered_context() {
        let payload = payload_of(&["memory", "session", "--project", "App"]);
        assert_eq!(payload.name, "load_session_context");
        expect_str(&payload, "project_name", "App");
        // T1.3 owns the default `details.review=pending` filter; the recall
        // path must not add its own review knob or bypass it.
        assert!(!payload.arguments.contains_key("review"));
    }

    #[test]
    fn memory_session_workspace_derives_project_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("demo-app");
        std::fs::create_dir(&root).expect("workspace");
        let payload = payload_of(&["memory", "session", "--workspace", root.to_str().unwrap()]);
        assert_eq!(payload.name, "load_session_context");
        expect_str(&payload, "project_name", "demo-app");
    }

    #[test]
    fn hook_payload_workspace_reads_workspace_roots_then_cwd() {
        let event = json!({
            "workspace_roots": ["/work/demo"],
            "cwd": "/other"
        });
        assert_eq!(
            session_hook_workspace(&event.to_string()),
            Some(PathBuf::from("/work/demo"))
        );
        let cwd_only = json!({ "cwd": "/work/demo" });
        assert_eq!(
            session_hook_workspace(&cwd_only.to_string()),
            Some(PathBuf::from("/work/demo"))
        );
        assert_eq!(session_hook_workspace("not json"), None);
    }

    #[test]
    fn recall_renders_relevant_bounded_memories_in_priority_order() {
        let out = render_recall(&recall_fixture(), None, None, None);
        assert!(out.contains("[rule] Use pnpm: Never npm in this repo."));
        assert!(out.contains("[decision] Use SQLite: WAL mode for local state."));
        assert!(out.contains("[fix] Flush WAL: Call PRAGMA wal_checkpoint."));
        assert!(out.contains("[gotcha] Windows path: Backslashes."));
        // T1.3 pending, personal, superseded and non-recall kinds never leak.
        assert!(!out.contains("Pending rule"));
        assert!(!out.contains("Personal choice"));
        assert!(!out.contains("Old fix"));
        assert!(!out.contains("Routine"));
        // Deduped by id: the rule appears once even though it is in two lists.
        assert_eq!(out.matches("[rule] Use pnpm").count(), 1);
        let rule = out.find("[rule]").expect("rule");
        let decision = out.find("[decision]").expect("decision");
        let fix = out.find("[fix]").expect("fix");
        assert!(rule < decision && decision < fix, "{out}");
    }

    #[test]
    fn recall_respects_limit_and_character_cap() {
        let out = render_recall(
            &recall_fixture(),
            Some(3),
            Some(300),
            Some(SessionVisibility::Team),
        );
        assert!(out.chars().count() <= 300, "{} chars", out.chars().count());
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4, "header + 3 memories: {out}");
        assert!(out.contains("[rule]"));
        assert!(out.contains("[decision]"));
        assert!(!out.contains("[fix]"));

        let tiny = render_recall(&recall_fixture(), Some(5), Some(200), None);
        assert!(
            tiny.chars().count() <= 200,
            "{} chars",
            tiny.chars().count()
        );
        assert!(tiny.contains("[rule]"));
    }

    #[test]
    fn recall_team_scope_excludes_personal_and_all_includes_it() {
        let team = render_recall(&recall_fixture(), None, None, Some(SessionVisibility::Team));
        assert!(!team.contains("Personal choice"));
        assert!(team.contains("Legacy rule"));
        let all = render_recall(&recall_fixture(), None, None, Some(SessionVisibility::All));
        assert!(all.contains("Personal choice"));
        assert!(all.contains("Ibis recall (current memory"));
    }

    #[test]
    fn recall_output_is_deterministic() {
        let first = render_recall(&recall_fixture(), Some(5), Some(2400), None);
        let second = render_recall(&recall_fixture(), Some(5), Some(2400), None);
        assert_eq!(first, second);
    }

    #[test]
    fn cursor_hook_output_is_json_and_fails_open() {
        let malformed = session_recall_output(
            SessionFormat::Cursor,
            Some("not json"),
            Some(5),
            Some(2400),
            Some(SessionVisibility::Team),
        );
        let value: Value = serde_json::from_str(&malformed).expect("cursor JSON");
        assert_eq!(value["additional_context"], "");

        let fixture = recall_fixture().to_string();
        let output = session_recall_output(
            SessionFormat::Cursor,
            Some(&fixture),
            Some(5),
            Some(2400),
            Some(SessionVisibility::Team),
        );
        let value: Value = serde_json::from_str(&output).expect("cursor JSON");
        let context = value["additional_context"].as_str().expect("context");
        assert!(context.chars().count() <= 2400);
        assert!(context.contains("[rule] Use pnpm"));
        assert!(context.contains("[decision] Use SQLite"));
        assert!(context.contains("[fix] Flush WAL"));
    }

    #[test]
    fn text_recall_is_empty_when_nothing_is_durable() {
        assert_eq!(
            session_recall_output(
                SessionFormat::Text,
                Some("{}"),
                Some(5),
                Some(2400),
                Some(SessionVisibility::Team)
            ),
            ""
        );
        assert_eq!(
            session_recall_output(
                SessionFormat::Text,
                None,
                Some(5),
                Some(2400),
                Some(SessionVisibility::Team)
            ),
            ""
        );
    }

    #[test]
    fn recall_flags_require_a_recall_format() {
        let err = execute_cli(
            ["memory", "session", "--format", "json", "--limit", "5"],
            |_| Ok(String::new()),
        )
        .expect_err("json + recall flag is a usage error");
        assert!(matches!(err, CliError::Usage(_)));
    }

    #[test]
    fn text_and_cursor_formats_dispatch_load_session_context() {
        let fixture = recall_fixture().to_string();
        let text = execute_cli(
            ["memory", "session", "--format", "text", "--project", "App"],
            |payload| {
                assert_eq!(payload.name, "load_session_context");
                Ok(fixture.clone())
            },
        );
        assert!(text.is_ok(), "{text:?}");

        let cursor = execute_cli(
            [
                "memory",
                "session",
                "--format",
                "cursor",
                "--project",
                "App",
            ],
            |_| Err(CliError::Transport("server down".to_string())),
        );
        // Cursor's command hook must stay fail-open.
        assert!(cursor.is_ok(), "{cursor:?}");
    }
}
