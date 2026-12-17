//! Raw observation capture: intentionally small
//! input surface; classification and consolidation happen separately.
//!
//! E15.5 bridge: an optional `citations` list (the `AgenticCitation`
//! evidence of an agentic ask) is rendered into a stable, bounded
//! `EVIDENCE:` block inside the observation `content`. Still one memory row
//! per capture — the evidence is text, not a separate table/edge.

use std::collections::{BTreeSet, HashSet};

use sha2::{Digest, Sha256};

use super::add::AddMemoryParams;
use super::capture_policy::{CaptureEvidence, CapturePolicy};
use super::redaction::redact_secrets;
use super::{bind, Bindings};
use crate::agentic_trust::{
    bounded_excerpt, AgenticCitation, CAPTURE_EVIDENCE_EXCERPT_RUNES, CAPTURE_EVIDENCE_MAX_ENTRIES,
};
use crate::error::{Result, SearchError};
use crate::search::SearchService;
use ibis_db::value::Value;

/// `CaptureObservationParams.
#[derive(Debug, Clone, Default)]
pub struct CaptureObservationParams {
    pub project_name: String,
    pub text: String,
    pub source: String,
    pub session_id: String,
    /// WQ-13 B2: harness id for the session binding (`unknown` when absent).
    pub harness: String,
    /// WQ-13 B2: current commit at capture time (`memory.session_commit` and
    /// the session `start_commit` on the first capture).
    pub commit: String,
    /// WQ-13 B2: branch recorded on the session row.
    pub branch: String,
    /// WQ-9 T4.2: optional turn identity (dedicated `memory.turn_id`).
    pub turn_id: String,
    /// WQ-9 T4.2: additional `derived_from` anchors.
    pub anchor_refs: Vec<String>,
    pub owner: String,
    /// Optional structured evidence from an agentic ask (E15.5). Empty =
    /// byte-identical behavior to a plain text capture.
    pub citations: Vec<AgenticCitation>,
}

/// Parses the optional `citations_json` MCP argument (E15.5): absent/empty
/// → `Vec::new()`; invalid JSON → an `invalid citations_json: ...` error
/// without any partial write.
pub fn parse_citations_json(raw: &str) -> std::result::Result<Vec<AgenticCitation>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(raw).map_err(|e| format!("invalid citations_json: {e}"))
}

/// Renders the capture content: `text` plus the bounded evidence block.
/// Without renderable citations the text is byte-identical (the block never
/// leaves a dangling `EVIDENCE:` header).
pub(crate) fn render_capture_content(text: &str, citations: &[AgenticCitation]) -> String {
    if citations.is_empty() {
        return text.to_string();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut overflow = 0usize;
    for citation in citations {
        // Drop citations with source_id, path and commit_hash all empty:
        // nothing identifies the source.
        if citation.source_id.trim().is_empty()
            && citation.path.trim().is_empty()
            && citation.commit_hash.trim().is_empty()
        {
            continue;
        }
        // Same dedup key as the citation catalog: source_id when non-empty,
        // else source_kind|path|commit_hash.
        let key = if !citation.source_id.trim().is_empty() {
            citation.source_id.trim().to_string()
        } else {
            format!(
                "{}|{}|{}",
                citation.source_kind, citation.path, citation.commit_hash
            )
        };
        if !seen.insert(key) {
            continue;
        }
        if lines.len() >= CAPTURE_EVIDENCE_MAX_ENTRIES {
            overflow += 1;
            continue;
        }
        lines.push(render_evidence_line(citation));
    }
    if overflow > 0 {
        tracing::warn!(
            "capture_observation: {overflow} citation(s) beyond the {CAPTURE_EVIDENCE_MAX_ENTRIES}-entry EVIDENCE cap"
        );
    }
    if lines.is_empty() {
        return text.to_string();
    }
    let mut content =
        String::with_capacity(text.len() + 16 + lines.iter().map(|l| l.len() + 1).sum::<usize>());
    content.push_str(text);
    content.push_str("\n\nEVIDENCE:\n");
    content.push_str(&lines.join("\n"));
    content
}

/// One stable evidence row: `- [kind] path @ commit score=… id=… excerpt="…"`
/// with empty fields omitted (`citation_id` is ask-local and never saved).
fn render_evidence_line(citation: &AgenticCitation) -> String {
    let mut line = String::from("- [");
    line.push_str(&escape_evidence_field(
        if citation.source_kind.trim().is_empty() {
            "unknown"
        } else {
            citation.source_kind.trim()
        },
    ));
    line.push(']');
    if !citation.path.trim().is_empty() {
        line.push(' ');
        line.push_str(&escape_evidence_field(citation.path.trim()));
    }
    if !citation.commit_hash.trim().is_empty() {
        line.push_str(" @ ");
        line.push_str(&escape_evidence_field(citation.commit_hash.trim()));
    }
    let score = if citation.score.is_finite() {
        citation.score
    } else {
        0.0
    };
    line.push_str(&format!(" score={score:.2}"));
    if !citation.source_id.trim().is_empty() {
        line.push_str(" id=");
        line.push_str(&escape_evidence_field(citation.source_id.trim()));
    }
    let excerpt = bounded_excerpt(&citation.excerpt, CAPTURE_EVIDENCE_EXCERPT_RUNES);
    if !excerpt.is_empty() {
        line.push_str(" excerpt=\"");
        line.push_str(&escape_evidence_field(&excerpt));
        line.push('"');
    }
    line
}

/// Escapes a value interpolated into the single-line EVIDENCE row so it can
/// never break the stable block shape: backslash, double quote and control
/// characters are escaped; everything else is kept verbatim.
fn escape_evidence_field(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c.is_control() => escaped.push_str(&format!("\\u{:04x}", c as u32)),
            c => escaped.push(c),
        }
    }
    escaped
}

impl SearchService {
    /// `CaptureObservation: records a raw, reusable observation with
    /// fixed lifecycle, visibility, confidence, and provenance fields.
    pub async fn capture_observation(
        &self,
        actor_ctx: &crate::ActorContext,
        params: &CaptureObservationParams,
    ) -> Result<String> {
        Ok(self
            .capture_observation_with_outcome(actor_ctx, params)
            .await?
            .0)
    }

    /// WQ-9 T2.4: the same capture plus the dynamics event the ingest hook
    /// produced (additive payload fields for the MCP handler).
    pub async fn capture_observation_with_outcome(
        &self,
        actor_ctx: &crate::ActorContext,
        params: &CaptureObservationParams,
    ) -> Result<(
        String,
        Option<crate::memory::dynamics::ingest::DynamicsEventOutcome>,
    )> {
        let mut source = params.source.trim().to_lowercase();
        if source.is_empty() {
            source = "agent".to_string();
        }
        match source.as_str() {
            "agent" | "tool" | "user" => {}
            other => {
                return Err(crate::error::SearchError::other(format!(
                    "observation source must be agent, tool, or user, got {other:?}"
                )));
            }
        }

        let confidence = 0.5;
        // WQ-13 B2: bind the conversation once, before the observation lands.
        // A capture without a session id keeps the pre-B2 behaviour (no row).
        let commit = super::session::normalize_commit(&params.commit);
        let branch = super::session::normalize_branch(&params.branch);
        let harness = normalize_harness(&params.harness);
        let actor = actor_ctx.resolve_actor(&params.owner);
        let session = if params.session_id.trim().is_empty() {
            None
        } else {
            // WQ-13 B6: a capture must bind to an assigned repo.
            let Some(repo_id) = super::repo_record_id(&params.project_name)? else {
                return Err(crate::error::SearchError::other(
                    "capture requires a project_name",
                ));
            };
            self.ensure_repo_row(&repo_id, &params.project_name).await?;
            self.resolve_or_create_session(
                &params.project_name,
                &params.session_id,
                &harness,
                &actor,
                &branch,
                &commit,
            )
            .await?
        };
        let provenance_session = session
            .as_ref()
            .map(|binding| binding.id.clone())
            .unwrap_or_else(|| params.session_id.trim().to_string());
        self.add_memory_with_outcome(
            actor_ctx,
            &mut AddMemoryParams {
                project_name: params.project_name.clone(),
                kind: "observation".to_string(),
                content: render_capture_content(&params.text, &params.citations),
                status: "current".to_string(),
                visibility: "team".to_string(),
                confidence: Some(confidence),
                owner: params.owner.clone(),
                provenance_agent: source,
                provenance_session,
                provenance_tool: "capture_observation".to_string(),
                derived_from: params.anchor_refs.clone(),
                turn_id: params.turn_id.clone(),
                session_commit: commit,
                dynamics: true,
                ..Default::default()
            },
        )
        .await
    }
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-12 T0.2 — deterministic session capture (`capture_session_delta`)
// ─────────────────────────────────────────────────────────────────────────

/// `details.capture` marker for a session digest (WQ-12 §6).
pub const SESSION_DELTA_CAPTURE: &str = "session_delta";

/// Hard cap on the canonical transcript lines accepted by one capture.
pub const MAX_TRANSCRIPT_LINES: usize = 20_000;
/// Per-turn text bound inside the digest.
pub const MAX_EVENT_CHARS: usize = 2_000;
/// Paths retained in `details.files_touched`.
pub const MAX_FILES_TOUCHED: usize = 50;
/// Canonical tool events retained in `details.tool_events`.
pub const MAX_TOOL_EVENTS: usize = 20;
/// Per-path bound.
pub const MAX_PATH_CHARS: usize = 512;
/// Harness id bound.
pub const MAX_HARNESS_CHARS: usize = 32;
/// Session id bound.
pub const MAX_SESSION_CHARS: usize = 128;
/// Turn id bound.
pub const MAX_TURN_CHARS: usize = 64;

/// Canonical semantic events (spec §5.2) stored in `details.tool_events`.
pub const CANONICAL_TOOL_EVENTS: [&str; 14] = [
    "file_edit",
    "file_create",
    "file_delete",
    "shell_command",
    "test_run",
    "build",
    "commit",
    "pr_create",
    "pr_merge",
    "config_change",
    "dependency_change",
    "schema_migration",
    "user_correction",
    "explicit_intent",
];

/// WQ-12 T1.1 — repo snapshot bounds. The CLI applies the same caps before
/// sending; the core re-applies them so a direct MCP caller cannot bypass the
/// contract. `MAX_REPO_STATE_CHARS` is the final serialized-JSON bound.
pub const MAX_REPO_FILES: usize = 30;
pub const MAX_REPO_COMMITS: usize = 10;
pub const MAX_REPO_PATH_CHARS: usize = 256;
pub const MAX_REPO_COMMIT_CHARS: usize = 160;
pub const MAX_REPO_DIFF_CHARS: usize = 800;
pub const MAX_REPO_NOTE_CHARS: usize = 240;
pub const MAX_REPO_STATE_CHARS: usize = 4_000;

/// Unknown tool names retained in `details.unknown_tool_events` (the capture
/// is never lost; the name is just not a canonical event).
pub const MAX_UNKNOWN_TOOL_EVENTS: usize = 10;
/// Per-name bound for the unknown-tool list.
pub const MAX_TOOL_NAME_CHARS: usize = 64;

/// One canonical semantic event. Classification is by behaviour (path,
/// command, output/exit code), never by a tool-name allowlist: a new tool that
/// writes a file or runs a command lands in the right bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CanonicalEvent {
    FileEdit,
    FileCreate,
    FileDelete,
    ShellCommand,
    TestRun,
    Build,
    Commit,
    PrCreate,
    PrMerge,
    ConfigChange,
    DependencyChange,
    SchemaMigration,
    UserCorrection,
    ExplicitIntent,
}

impl CanonicalEvent {
    /// Every canonical event, in the stable order used by
    /// [`CANONICAL_TOOL_EVENTS`].
    pub const ALL: [CanonicalEvent; 14] = [
        CanonicalEvent::FileEdit,
        CanonicalEvent::FileCreate,
        CanonicalEvent::FileDelete,
        CanonicalEvent::ShellCommand,
        CanonicalEvent::TestRun,
        CanonicalEvent::Build,
        CanonicalEvent::Commit,
        CanonicalEvent::PrCreate,
        CanonicalEvent::PrMerge,
        CanonicalEvent::ConfigChange,
        CanonicalEvent::DependencyChange,
        CanonicalEvent::SchemaMigration,
        CanonicalEvent::UserCorrection,
        CanonicalEvent::ExplicitIntent,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CanonicalEvent::FileEdit => "file_edit",
            CanonicalEvent::FileCreate => "file_create",
            CanonicalEvent::FileDelete => "file_delete",
            CanonicalEvent::ShellCommand => "shell_command",
            CanonicalEvent::TestRun => "test_run",
            CanonicalEvent::Build => "build",
            CanonicalEvent::Commit => "commit",
            CanonicalEvent::PrCreate => "pr_create",
            CanonicalEvent::PrMerge => "pr_merge",
            CanonicalEvent::ConfigChange => "config_change",
            CanonicalEvent::DependencyChange => "dependency_change",
            CanonicalEvent::SchemaMigration => "schema_migration",
            CanonicalEvent::UserCorrection => "user_correction",
            CanonicalEvent::ExplicitIntent => "explicit_intent",
        }
    }

    /// Parses a canonical name (plus the aliases used by older hooks).
    pub fn parse(raw: &str) -> Option<Self> {
        let value = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match value.as_str() {
            "file_edit" | "fileedit" | "edit" => Some(CanonicalEvent::FileEdit),
            "file_create" | "create_file" => Some(CanonicalEvent::FileCreate),
            "file_delete" | "delete_file" => Some(CanonicalEvent::FileDelete),
            "shell_command" | "shell" | "command" => Some(CanonicalEvent::ShellCommand),
            "test_run" | "test" | "tests" => Some(CanonicalEvent::TestRun),
            "build" => Some(CanonicalEvent::Build),
            "commit" => Some(CanonicalEvent::Commit),
            "pr_create" | "pr" | "pull_request" => Some(CanonicalEvent::PrCreate),
            "pr_merge" | "merge_pr" => Some(CanonicalEvent::PrMerge),
            "config_change" | "config" => Some(CanonicalEvent::ConfigChange),
            "dependency_change" | "dependency" | "deps" => Some(CanonicalEvent::DependencyChange),
            "schema_migration" | "migration" => Some(CanonicalEvent::SchemaMigration),
            "user_correction" | "correction" => Some(CanonicalEvent::UserCorrection),
            "explicit_intent" | "intent" => Some(CanonicalEvent::ExplicitIntent),
            _ => None,
        }
    }

    /// Fast-path signal for this event (`None` for `shell_command`, which is
    /// activity but not durable work).
    pub fn signal(self) -> Option<super::capture_policy::CaptureSignal> {
        super::capture_policy::CaptureSignal::resolve(self.as_str())
    }

    /// A write-ish file event (used for `files_changed` evidence).
    pub fn is_file_write(self) -> bool {
        matches!(
            self,
            CanonicalEvent::FileEdit
                | CanonicalEvent::FileCreate
                | CanonicalEvent::FileDelete
                | CanonicalEvent::ConfigChange
                | CanonicalEvent::DependencyChange
                | CanonicalEvent::SchemaMigration
        )
    }
}

/// One canonical transcript event. `cases/*.jsonl` uses exactly this shape
/// (`{"type":"user","text":"…"}`, `{"type":"tool","name":"…","input":{…}}`,
/// `{"type":"end","completed":true}`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SessionEvent {
    Session {
        session_id: String,
        harness: String,
        #[serde(default)]
        project: Option<String>,
    },
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Tool {
        name: String,
        #[serde(default)]
        input: Option<serde_json::Value>,
        #[serde(default)]
        output: Option<serde_json::Value>,
    },
    /// WQ-12 T1.1 — harness-independent repo snapshot injected by the CLI.
    /// It is metadata, not a turn: the digest renders a bounded `REPO:` line
    /// and the canonical events derived from the changed paths.
    Repo {
        state: serde_json::Value,
    },
    End {
        #[serde(default = "default_completed")]
        completed: bool,
    },
}

fn default_completed() -> bool {
    true
}

/// Parses the canonical JSONL transcript. Blank lines are skipped; every
/// other line must be one [`SessionEvent`]. The line cap bounds the work a
/// malformed or hostile transcript can cause.
pub fn parse_transcript_jsonl(raw: &str) -> std::result::Result<Vec<SessionEvent>, String> {
    let mut events = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if events.len() >= MAX_TRANSCRIPT_LINES {
            return Err(format!(
                "transcript has more than {MAX_TRANSCRIPT_LINES} events; refusing to parse"
            ));
        }
        let event: SessionEvent = serde_json::from_str(line)
            .map_err(|e| format!("invalid transcript line {}: {e}", index + 1))?;
        events.push(event);
    }
    if events.is_empty() {
        return Err("transcript is empty".to_string());
    }
    Ok(events)
}

/// The bounded, redacted digest produced from one transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDigest {
    pub text: String,
    pub files_touched: Vec<String>,
    pub tool_events: Vec<String>,
    pub completed: bool,
    pub redactions: usize,
    pub session_id: String,
    pub harness: String,
    /// WQ-12 T1.1: total tool calls seen (including unknown tools) for the
    /// `TOOL_CALLS:` digest header.
    pub tool_calls: u32,
    /// WQ-12 T1.1: normalized repo snapshot rendered as `REPO: {json}`
    /// (`None` for transcript-only sessions).
    pub repo_state: Option<String>,
}

/// Builds the bounded digest from canonical events. The first two turns and
/// the most recent `max_turns - 2` turns are kept when the session is longer
/// than the cap: the opening intent and the final state both survive.
pub fn build_session_digest(
    events: &[SessionEvent],
    policy: &CapturePolicy,
    turn_id: &str,
) -> std::result::Result<SessionDigest, String> {
    if events.is_empty() {
        return Err("transcript has no events".to_string());
    }
    let mut session_id = String::new();
    let mut harness = String::new();
    let mut completed = false;
    let mut turns: Vec<&SessionEvent> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut tools: Vec<String> = Vec::new();
    let mut tool_calls: u32 = 0;
    let mut repo_state: Option<serde_json::Value> = None;

    for event in events {
        match event {
            SessionEvent::Session {
                session_id: id,
                harness: h,
                ..
            } => {
                if session_id.is_empty() {
                    session_id = id.trim().chars().take(MAX_SESSION_CHARS).collect();
                }
                if harness.is_empty() {
                    harness = normalize_harness(h);
                }
            }
            SessionEvent::End { completed: done } => completed = *done,
            SessionEvent::User { text } => {
                turns.push(event);
                for signal in user_signals(text, policy) {
                    push_unique(&mut tools, signal.as_str().to_string());
                }
            }
            SessionEvent::Assistant { text: _ } => turns.push(event),
            SessionEvent::Tool {
                name,
                input,
                output,
            } => {
                turns.push(event);
                tool_calls = tool_calls.saturating_add(1);
                // Semantic classification: behaviour (path/command/output),
                // not the tool name. An unknown tool still lands in the
                // digest; it simply contributes no canonical event.
                for signal in classify_tool(name, input.as_ref(), output.as_ref()) {
                    push_unique(&mut tools, signal.as_str().to_string());
                }
                if let Some(input) = input {
                    collect_paths(input, &mut files);
                }
                if let Some(output) = output {
                    collect_paths(output, &mut files);
                }
            }
            SessionEvent::Repo { state } => match normalize_repo_state(state) {
                Some(state) => repo_state = Some(state),
                None => tracing::warn!("session capture: ignoring malformed repo state"),
            },
        }
    }

    // WQ-12 T1.1: the repo says *what* changed; the transcript says why. The
    // snapshot is harness-independent evidence, so its paths/commits feed the
    // digest header and the canonical signal set even when the transcript
    // never mentions them.
    if let Some(repo) = &repo_state {
        for path in repo_paths(repo) {
            files.push(path);
        }
        for event in repo_events(repo) {
            push_unique(&mut tools, event.as_str().to_string());
        }
    }

    files = normalize_list(files, MAX_FILES_TOUCHED, MAX_PATH_CHARS);
    tools = normalize_list(tools, MAX_TOOL_EVENTS, 64);

    let mut text = String::new();
    text.push_str("SESSION: ");
    text.push_str(if session_id.is_empty() {
        "unknown"
    } else {
        &session_id
    });
    text.push('\n');
    text.push_str("HARNESS: ");
    text.push_str(if harness.is_empty() {
        "unknown"
    } else {
        &harness
    });
    text.push('\n');
    text.push_str("TURN: ");
    text.push_str(if turn_id.trim().is_empty() {
        "0"
    } else {
        turn_id.trim()
    });
    text.push('\n');
    text.push_str("COMPLETED: ");
    text.push_str(if completed { "true" } else { "false" });
    text.push('\n');
    let files_line = if files.is_empty() {
        "-".to_string()
    } else {
        files.join(", ")
    };
    text.push_str("FILES: ");
    text.push_str(&files_line);
    text.push('\n');
    let tools_line = if tools.is_empty() {
        "-".to_string()
    } else {
        tools.join(", ")
    };
    text.push_str("EVENTS: ");
    text.push_str(&tools_line);
    text.push('\n');
    text.push_str("TOOL_CALLS: ");
    text.push_str(&tool_calls.to_string());
    text.push('\n');
    if let Some(repo) = &repo_state {
        text.push_str("REPO: ");
        let rendered = serde_json::to_string(repo).unwrap_or_else(|_| "{}".to_string());
        text.push_str(&rendered);
        text.push('\n');
    }
    text.push_str("---\n");

    let max_turns = policy.max_turns as usize;
    let (selected, omitted) = select_turns(&turns, max_turns);
    if omitted > 0 {
        text.push_str(&format!("[... {omitted} earlier event(s) omitted ...]\n"));
    }
    for event in selected {
        match event {
            SessionEvent::User { text: body } => {
                text.push_str("[user] ");
                text.push_str(&bounded(body, MAX_EVENT_CHARS));
                text.push('\n');
            }
            SessionEvent::Assistant { text: body } => {
                text.push_str("[assistant] ");
                text.push_str(&bounded(body, MAX_EVENT_CHARS));
                text.push('\n');
            }
            SessionEvent::Tool {
                name,
                input,
                output,
            } => {
                text.push_str("[tool:");
                text.push_str(&bounded(name, 64));
                text.push(']');
                if let Some(input) = input {
                    text.push_str(" input=");
                    text.push_str(&bounded_json(input));
                }
                if let Some(output) = output {
                    text.push_str(" output=");
                    text.push_str(&bounded_json(output));
                }
                text.push('\n');
            }
            SessionEvent::Session { .. } | SessionEvent::End { .. } | SessionEvent::Repo { .. } => {
            }
        }
    }

    let mut text = truncate_with_suffix(&text, policy.max_delta_chars, "\n[... truncated ...]");
    let mut redactions = 0;
    if policy.redact {
        let outcome = redact_secrets(&text);
        text = outcome.text;
        redactions = outcome.redactions;
    }

    Ok(SessionDigest {
        text,
        files_touched: files,
        tool_events: tools,
        completed,
        redactions,
        session_id,
        harness,
        tool_calls,
        repo_state: repo_state
            .as_ref()
            .and_then(|state| serde_json::to_string(state).ok()),
    })
}

/// `capture_session_delta` input. The digest is already bounded by the
/// builder; the core caps/redacts again so a direct MCP caller cannot bypass
/// the policy.
#[derive(Debug, Clone, Default)]
pub struct SessionCaptureParams {
    pub project_name: String,
    pub harness: String,
    pub session_id: String,
    pub turn_id: String,
    pub digest: String,
    pub files_touched: Vec<String>,
    pub tool_events: Vec<String>,
    pub completed: bool,
    /// `agent` | `tool` (default) | `user`.
    pub source: String,
    pub owner: String,
    /// `team` (default) | `personal`.
    pub visibility: String,
    /// WQ-13 B2: server-side fallback commit when the digest carries no
    /// `REPO:` block (the repo snapshot head wins when present).
    pub commit: String,
    /// WQ-13 B2: server-side fallback branch for the session row.
    pub branch: String,
    /// WQ-13 B2: explicit close signal from the harness. The row's
    /// `ended_at` is set once; a replay is idempotent. Never set on an
    /// ordinary stop hook (a stop is not the end of the conversation).
    pub close_session: bool,
}

/// Result of one session capture. `duplicate=true` means the `capture_hash`
/// was already present and no second row was written.
#[derive(Debug, Clone, Default)]
pub struct SessionCaptureOutcome {
    pub id: String,
    pub duplicate: bool,
    /// `mode=off` (no capture) or a `signals`-mode gate miss.
    pub disabled: bool,
    /// WQ-12 T1.1: the `signals` gate rejected this delta (no row written).
    pub skipped: bool,
    /// `fast` | `queued` (the fast/slow queue label; `skip` when gated).
    pub priority: String,
    /// Canonical signals that matched the fast-path vocabulary.
    pub signals: Vec<String>,
    pub redactions: usize,
    pub capture_hash: String,
    pub dynamics: Option<super::dynamics::ingest::DynamicsEventOutcome>,
}

impl SearchService {
    /// WQ-12 T0.2: deterministic session capture. `mode=off` is a no-op
    /// (`disabled=true`), replay of the same `(project, session, turn, digest)`
    /// returns the existing row (`duplicate=true`), and the stored content is
    /// capped/redacted by `memory.capture.*`.
    pub async fn capture_session_delta(
        &self,
        actor_ctx: &crate::ActorContext,
        params: &SessionCaptureParams,
    ) -> Result<SessionCaptureOutcome> {
        if !self.capture.enabled() {
            return Ok(SessionCaptureOutcome {
                disabled: true,
                ..Default::default()
            });
        }

        let project_name = params.project_name.trim();
        if project_name.is_empty() {
            return Err(SearchError::other("project_name is required"));
        }
        let session_id = bounded_trim(&params.session_id, MAX_SESSION_CHARS);
        if session_id.is_empty() {
            return Err(SearchError::other("session_id is required"));
        }
        let harness = normalize_harness(&params.harness);
        let turn_id = bounded_trim(&params.turn_id, MAX_TURN_CHARS);
        let turn_id = if turn_id.is_empty() {
            "0".to_string()
        } else {
            turn_id
        };
        let visibility = match params.visibility.trim().to_lowercase().as_str() {
            "" | "team" => "team",
            "personal" => "personal",
            other => {
                return Err(SearchError::other(format!(
                    "visibility must be team or personal, got {other:?}"
                )))
            }
        };
        if visibility == "personal" && params.owner.trim().is_empty() {
            return Err(SearchError::other(
                "personal session capture requires an owner",
            ));
        }
        let source = match params.source.trim().to_lowercase().as_str() {
            "" | "tool" => "tool",
            "agent" => "agent",
            "user" => "user",
            other => {
                return Err(SearchError::other(format!(
                    "source must be agent, tool or user, got {other:?}"
                )))
            }
        };

        let digest = truncate_with_suffix(
            params.digest.trim(),
            self.capture.max_delta_chars,
            "\n[... truncated ...]",
        );
        if digest.is_empty() {
            return Err(SearchError::other("digest is required"));
        }
        let (digest, redactions) = if self.capture.redact {
            let outcome = redact_secrets(&digest);
            (outcome.text, outcome.redactions)
        } else {
            (digest, 0)
        };
        // WQ-12 T1.1: the repo snapshot rides in the digest (`REPO: {json}`),
        // so it is covered by the same cap/redaction/hash as the transcript.
        // A malformed/absent block is not an error (fail open).
        let repo_state = digest_repo_state(&digest);
        // WQ-13 B2: the repo snapshot is the most precise source of the
        // capture commit. `base_head` is the first-capture head persisted by
        // the CLI, so it is the session `start_commit`; `head` is the commit
        // this capture belongs to. A digest without a snapshot falls back to
        // the server-side repo session.
        let repo_head = repo_state_string(&repo_state, "head");
        let repo_base_head = repo_state_string(&repo_state, "base_head");
        let repo_branch = repo_state_string(&repo_state, "branch");
        let current_commit = super::session::normalize_commit(if repo_head.is_empty() {
            &params.commit
        } else {
            &repo_head
        });
        let start_commit = super::session::normalize_commit(if repo_base_head.is_empty() {
            &current_commit
        } else {
            &repo_base_head
        });
        let branch = super::session::normalize_branch(if repo_branch.is_empty() {
            &params.branch
        } else {
            &repo_branch
        });
        // The digest header is authoritative for an aborted turn; a caller
        // that repeats `completed=true` cannot fast-path a digest that says
        // `COMPLETED: false`.
        let completed = digest_completed(&digest).unwrap_or(params.completed);
        let mut files_touched = normalize_list(
            params.files_touched.clone(),
            MAX_FILES_TOUCHED,
            MAX_PATH_CHARS,
        );
        if let Some(repo) = &repo_state {
            for path in repo_paths(repo) {
                files_touched.push(path);
            }
            files_touched = normalize_list(files_touched, MAX_FILES_TOUCHED, MAX_PATH_CHARS);
        }
        let (mut tool_events, unknown_tool_events) =
            normalize_tool_events(params.tool_events.clone());
        // Digest-only callers may not repeat the canonical events: the digest
        // header is always merged (it is the authoritative summary).
        for event in digest_events(&digest) {
            if let Some(event) = CanonicalEvent::parse(&event) {
                push_unique(&mut tool_events, event.as_str().to_string());
            }
        }
        if let Some(repo) = &repo_state {
            for event in repo_events(repo) {
                push_unique(&mut tool_events, event.as_str().to_string());
            }
        }
        tool_events.truncate(MAX_TOOL_EVENTS);

        // WQ-12 T1.1 fast/slow queue. In `full`/`hybrid` the digest is always
        // written and the signals only choose priority; `signals` is the only
        // mode where the fast path is a gate. An unknown tool contributes no
        // canonical event, so it can never force the fast path (it still
        // never loses the capture in `full`/`hybrid`).
        let signals: Vec<super::capture_policy::CaptureSignal> = tool_events
            .iter()
            .filter_map(|event| super::capture_policy::CaptureSignal::resolve(event))
            .collect();
        let file_writes = tool_events
            .iter()
            .filter(|event| {
                CanonicalEvent::parse(event)
                    .map(CanonicalEvent::is_file_write)
                    .unwrap_or(false)
            })
            .count() as u32;
        let repo_files = repo_state
            .as_ref()
            .map(|repo| repo_paths(repo).len() as u32)
            .unwrap_or(0);
        let evidence = CaptureEvidence {
            files_changed: file_writes.max(repo_files),
            tool_calls: tool_events.len() as u32,
            completed,
            signals: &signals,
        };
        let decision = self.capture.decide(&evidence);
        let priority = decision.as_str().to_string();
        let signal_names: Vec<String> = {
            let mut names: Vec<String> = Vec::new();
            for signal in &signals {
                let name = signal.as_str().to_string();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            names
        };
        let capture_hash = session_capture_hash(project_name, &session_id, &turn_id, &digest);
        if !decision.captures() {
            if params.close_session {
                if let Err(err) = self
                    .close_session(project_name, &session_id, &harness)
                    .await
                {
                    tracing::warn!("capture_session_delta: close on skipped capture failed: {err}");
                }
            }
            return Ok(SessionCaptureOutcome {
                disabled: true,
                skipped: true,
                priority,
                signals: signal_names,
                redactions,
                capture_hash,
                ..Default::default()
            });
        }

        if let Some(existing) = self
            .find_session_delta_by_hash(project_name, &capture_hash)
            .await?
        {
            if params.close_session {
                if let Err(err) = self
                    .close_session(project_name, &session_id, &harness)
                    .await
                {
                    tracing::warn!("capture_session_delta: close on replay failed: {err}");
                }
            }
            return Ok(SessionCaptureOutcome {
                id: existing,
                duplicate: true,
                priority,
                signals: signal_names,
                redactions,
                capture_hash,
                ..Default::default()
            });
        }

        // WQ-13 B2: the row is only created for a capture that will land
        // (a replay or a gated capture must never mint a session).
        let actor = actor_ctx.resolve_actor(&params.owner);
        let Some(repo_id) = super::repo_record_id(project_name)? else {
            return Err(crate::error::SearchError::other(
                "session capture requires a project_name",
            ));
        };
        self.ensure_repo_row(&repo_id, project_name).await?;
        let session = self
            .resolve_or_create_session(
                project_name,
                &session_id,
                &harness,
                &actor,
                &branch,
                &start_commit,
            )
            .await?;
        let provenance_session = session
            .as_ref()
            .map(|binding| binding.id.clone())
            .unwrap_or_else(|| session_id.clone());

        let tool_calls = digest_tool_calls(&digest).unwrap_or(tool_events.len() as u32);
        let mut details = serde_json::json!({
            "capture": SESSION_DELTA_CAPTURE,
            "capture_hash": capture_hash.clone(),
            "harness": harness.clone(),
            "turn_id": turn_id,
            "files_touched": files_touched,
            "tool_events": tool_events,
            "completed": completed,
            "policy_version": self.capture.policy_version,
            "capture_priority": priority.clone(),
            "capture_signals": signal_names.clone(),
            "tool_calls": tool_calls,
            "unknown_tool_events": unknown_tool_events,
        });
        if let Some(repo) = repo_state {
            details["repo_state"] = repo;
        }
        let (id, dynamics) = self
            .add_memory_with_outcome(
                actor_ctx,
                &mut AddMemoryParams {
                    project_name: project_name.to_string(),
                    kind: "observation".to_string(),
                    content: digest,
                    status: "current".to_string(),
                    visibility: visibility.to_string(),
                    owner: params.owner.trim().to_string(),
                    confidence: Some(0.5),
                    provenance_agent: source.to_string(),
                    provenance_session,
                    provenance_tool: format!("hook:{harness}"),
                    session_commit: current_commit,
                    details: Some(details),
                    dynamics: true,
                    ..Default::default()
                },
            )
            .await?;
        if params.close_session {
            if let Err(err) = self
                .close_session(project_name, &session_id, &harness)
                .await
            {
                tracing::warn!("capture_session_delta: explicit close failed: {err}");
            }
        }
        // One id shape for both branches (`memory:mem_…`), so a caller can
        // compare the create and replay results.
        let id = super::memory_record_key(&id)
            .map(|key| format!("memory:{key}"))
            .unwrap_or(id);

        Ok(SessionCaptureOutcome {
            id,
            duplicate: false,
            disabled: false,
            skipped: false,
            priority,
            signals: signal_names,
            redactions,
            capture_hash,
            dynamics,
        })
    }

    async fn find_session_delta_by_hash(
        &self,
        project_name: &str,
        capture_hash: &str,
    ) -> Result<Option<String>> {
        let db = self.require_db()?;
        // `project` is a record literal in the memory row (`repo:⟨…⟩`), so it
        // interpolates like the add path instead of binding a string.
        let Some(project_id) = super::repo_record_id(project_name)? else {
            return Ok(None);
        };
        let sql = format!(
            "SELECT id FROM memory WHERE project = {project_id} AND kind = 'observation' \
             AND details.capture = 'session_delta' AND details.capture_hash = $hash LIMIT 1;"
        );
        let bindings: Bindings = vec![("hash".into(), Value::from_t(capture_hash))];
        let outcome = db.smart_query(&sql, bind(bindings)).await.map_err(|e| {
            SearchError::other(format!("capture_session_delta idempotency lookup: {e}"))
        })?;
        let rows = crate::rows::normalize_rows(&outcome).unwrap_or_default();
        let raw = crate::rows::object_rows(&rows)
            .into_iter()
            .next()
            .map(|row| crate::rows::record_id(crate::rows::field(row, "id")))
            .unwrap_or_default();
        if raw.is_empty() {
            return Ok(None);
        }
        // Normalize the Surreal record form (`memory:⟨mem_…⟩`) to the same
        // `memory:mem_…` shape `add_memory` returns.
        let key = super::memory_record_key(&raw)
            .map_err(|e| SearchError::other(format!("session capture lookup id: {e}")))?;
        Ok(Some(format!("memory:{key}")))
    }
}

fn session_capture_hash(project: &str, session: &str, turn: &str, digest: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(project.as_bytes());
    hasher.update([0x1f]);
    hasher.update(session.as_bytes());
    hasher.update([0x1f]);
    hasher.update(turn.as_bytes());
    hasher.update([0x1f]);
    hasher.update(digest.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(crate) fn normalize_harness(raw: &str) -> String {
    let value = raw.trim().to_lowercase();
    let value: String = value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(MAX_HARNESS_CHARS)
        .collect();
    if value.is_empty() {
        "unknown".to_string()
    } else {
        value
    }
}

fn bounded_trim(raw: &str, max_chars: usize) -> String {
    raw.trim().chars().take(max_chars).collect()
}

fn bounded(raw: &str, max_chars: usize) -> String {
    truncate_with_suffix(raw.trim(), max_chars, "...")
}

fn bounded_json(value: &serde_json::Value) -> String {
    let rendered = serde_json::to_string(value).unwrap_or_else(|_| "\"<invalid>\"".to_string());
    bounded(&rendered, MAX_EVENT_CHARS)
}

fn truncate_with_suffix(text: &str, max_chars: usize, suffix: &str) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let suffix_chars = suffix.chars().count();
    if max_chars <= suffix_chars {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - suffix_chars).collect();
    out.push_str(suffix);
    out
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn normalize_list(values: Vec<String>, cap: usize, max_chars: usize) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for value in values {
        let value = value.trim();
        if value.is_empty() || value.chars().count() > max_chars {
            continue;
        }
        if seen.insert(value.to_string()) {
            out.push(value.to_string());
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

/// Normalizes a caller-supplied event list. Known canonical names pass
/// through; a tool name is classified semantically as a last resort. An
/// unknown name is **not dropped**: it goes to the bounded
/// `unknown_tool_events` list, so the capture is never lost (it just cannot
/// force the fast path).
fn normalize_tool_events(values: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut out = Vec::new();
    let mut unknown = Vec::new();
    for value in values {
        let raw = value.trim();
        if raw.is_empty() {
            continue;
        }
        let canonical = CanonicalEvent::parse(raw).or_else(|| classify_name(raw));
        match canonical {
            Some(canonical) => {
                if !out.contains(&canonical.as_str().to_string()) {
                    out.push(canonical.as_str().to_string());
                }
            }
            None => {
                let name: String = raw.chars().take(MAX_TOOL_NAME_CHARS).collect();
                if !unknown.contains(&name) && unknown.len() < MAX_UNKNOWN_TOOL_EVENTS {
                    unknown.push(name);
                }
                tracing::warn!(
                    "capture_session_delta: unknown tool event {raw:?} kept in unknown_tool_events"
                );
            }
        }
        if out.len() >= MAX_TOOL_EVENTS {
            break;
        }
    }
    (out, unknown)
}

/// WQ-12 T1.1 — semantic classification of one tool call.
///
/// The rules are behavioural, not a name allowlist:
/// - a `command` field is a shell command unless it is an editor action with
///   a path (then it is a file event);
/// - test/build/lint commands, commit/PR commands, package managers and
///   migrations map onto their canonical event;
/// - a path with write evidence is a file event; a manifest/config/schema
///   path refines it to `dependency_change`/`config_change`/`schema_migration`;
/// - a name-only fallback exists for tools that expose neither a path nor a
///   command (e.g. a `git_commit` tool with a `message` field).
pub fn classify_tool(
    name: &str,
    input: Option<&serde_json::Value>,
    output: Option<&serde_json::Value>,
) -> Vec<CanonicalEvent> {
    let mut out = Vec::new();
    let paths = input.map(paths_of).unwrap_or_default();
    if let Some(command) = input.and_then(input_command) {
        if is_editor_action(&command, &paths) {
            for path in &paths {
                if let Some(event) = file_event(name, input, output, path, Some(&command)) {
                    push_event(&mut out, path_signal(path).unwrap_or(event));
                }
            }
            // `view`/`read` editor actions are read-only: no file event.
            if !is_editor_read(&command) && out.is_empty() {
                if let Some(event) = classify_name(name) {
                    push_event(&mut out, event);
                }
            }
            return out;
        }
        for event in classify_shell_command(&command) {
            push_event(&mut out, event);
        }
        return out;
    }
    for path in &paths {
        if let Some(event) = file_event(name, input, output, path, None) {
            push_event(&mut out, path_signal(path).unwrap_or(event));
        }
    }
    if out.is_empty() {
        if let Some(event) = classify_name(name) {
            push_event(&mut out, event);
        }
    }
    out
}

fn push_event(out: &mut Vec<CanonicalEvent>, event: CanonicalEvent) {
    if !out.contains(&event) {
        out.push(event);
    }
}

fn paths_of(value: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    collect_paths(value, &mut out);
    out
}

/// Extracts the command from the input keys used by shell/terminal tools.
fn input_command(input: &serde_json::Value) -> Option<String> {
    let map = input.as_object()?;
    for key in ["command", "cmd", "script", "shell_command", "command_line"] {
        match map.get(key) {
            Some(serde_json::Value::String(s)) => {
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.chars().take(512).collect());
                }
            }
            Some(serde_json::Value::Array(items)) => {
                let joined = items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                if !joined.trim().is_empty() {
                    return Some(joined.chars().take(512).collect());
                }
            }
            _ => {}
        }
    }
    None
}

fn input_flag(input: Option<&serde_json::Value>, keys: &[&str]) -> bool {
    let Some(serde_json::Value::Object(map)) = input else {
        return false;
    };
    keys.iter().any(|key| match map.get(*key) {
        Some(serde_json::Value::Bool(true)) => true,
        Some(serde_json::Value::String(s)) => {
            matches!(s.trim().to_lowercase().as_str(), "true" | "1" | "yes")
        }
        _ => false,
    })
}

const EDIT_MARKER_KEYS: [&str; 12] = [
    "old_string",
    "new_string",
    "old_str",
    "new_str",
    "old_text",
    "new_text",
    "oldText",
    "newText",
    "patch",
    "diff",
    "edits",
    "replace",
];

const CONTENT_KEYS: [&str; 6] = [
    "content",
    "contents",
    "file_text",
    "new_string",
    "new_text",
    "newText",
];

fn input_has_edit_marker(input: Option<&serde_json::Value>) -> bool {
    let Some(serde_json::Value::Object(map)) = input else {
        return false;
    };
    EDIT_MARKER_KEYS
        .iter()
        .any(|key| map.get(*key).is_some_and(|value| !value.is_null()))
}

fn input_has_content(input: Option<&serde_json::Value>) -> bool {
    let Some(serde_json::Value::Object(map)) = input else {
        return false;
    };
    CONTENT_KEYS.iter().any(|key| {
        map.get(*key)
            .is_some_and(|value| value.as_str().is_some_and(|text| !text.trim().is_empty()))
    })
}

fn output_has_write_evidence(output: Option<&serde_json::Value>) -> bool {
    let Some(output) = output else {
        return false;
    };
    match output {
        serde_json::Value::Object(map) => {
            for key in [
                "bytes_written",
                "written",
                "created",
                "updated",
                "modified",
                "edits",
            ] {
                let Some(value) = map.get(key) else {
                    continue;
                };
                if value.is_null() || value.as_bool() == Some(false) {
                    continue;
                }
                if value.as_array().is_some_and(|items| items.is_empty()) {
                    continue;
                }
                return true;
            }
            // A bare `{"ok": true}` from a path-bearing tool is write
            // evidence; a read tool normally returns content/text/result.
            map.get("ok").and_then(serde_json::Value::as_bool) == Some(true)
                && !map.contains_key("content")
                && !map.contains_key("text")
                && !map.contains_key("result")
        }
        serde_json::Value::String(text) => {
            let lower = text.trim_start().to_lowercase();
            [
                "edited ",
                "created ",
                "wrote ",
                "written ",
                "updated ",
                "modified ",
                "removed ",
                "deleted ",
                "applied ",
                "saved ",
            ]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
        }
        _ => false,
    }
}

fn output_has_delete_marker(output: Option<&serde_json::Value>) -> bool {
    let Some(output) = output else {
        return false;
    };
    match output {
        serde_json::Value::Object(map) => ["deleted", "removed", "unlinked"]
            .iter()
            .any(|key| map.get(*key).and_then(serde_json::Value::as_bool) == Some(true)),
        serde_json::Value::String(text) => {
            let lower = text.trim_start().to_lowercase();
            lower.starts_with("deleted ") || lower.starts_with("removed ")
        }
        _ => false,
    }
}

fn is_editor_action(command: &str, paths: &[String]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let first = command
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase();
    matches!(
        first.as_str(),
        "view"
            | "read"
            | "show"
            | "cat"
            | "create"
            | "new"
            | "touch"
            | "str_replace"
            | "insert"
            | "undo_edit"
            | "edit"
            | "write"
            | "delete"
            | "remove"
            | "rm"
            | "unlink"
            | "rename"
            | "move"
            | "append"
            | "patch"
            | "apply_patch"
    )
}

fn is_editor_read(command: &str) -> bool {
    let first = command
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase();
    matches!(first.as_str(), "view" | "read" | "show" | "cat")
}

fn file_event(
    name: &str,
    input: Option<&serde_json::Value>,
    output: Option<&serde_json::Value>,
    path: &str,
    editor_command: Option<&str>,
) -> Option<CanonicalEvent> {
    if path.trim().is_empty() {
        return None;
    }
    let name = name.to_lowercase();
    let command = editor_command.unwrap_or("").to_lowercase();
    if matches!(command.as_str(), "view" | "read" | "show" | "cat") {
        return None;
    }
    if matches!(command.as_str(), "delete" | "remove" | "rm" | "unlink")
        || name.contains("delete")
        || name.contains("remove")
        || name.contains("unlink")
        || input_flag(input, &["delete", "remove", "deleted"])
        || output_has_delete_marker(output)
    {
        return Some(CanonicalEvent::FileDelete);
    }
    if matches!(command.as_str(), "create" | "new" | "touch")
        || name.contains("create")
        || name.contains("new_file")
        || name.contains("newfile")
        || input_flag(input, &["create", "new_file", "newfile"])
    {
        return Some(CanonicalEvent::FileCreate);
    }
    let write = input_has_edit_marker(input)
        || input_has_content(input)
        || input_flag(input, &["write", "overwrite", "append", "edit"])
        || output_has_write_evidence(output)
        || name.contains("edit")
        || name.contains("write")
        || name.contains("patch")
        || name.contains("replace")
        || name.contains("insert")
        || name.contains("apply_patch")
        || name.contains("str_replace");
    if write {
        Some(CanonicalEvent::FileEdit)
    } else {
        None
    }
}

/// Classifies a shell command, including compound commands (`&&`, `||`, `;`).
fn classify_shell_command(command: &str) -> Vec<CanonicalEvent> {
    let mut out = Vec::new();
    for segment in split_command_segments(command) {
        let tokens = command_tokens(&segment);
        if tokens.is_empty() {
            continue;
        }
        let event = if is_pr_merge(&tokens) {
            CanonicalEvent::PrMerge
        } else if is_pr_create(&tokens) {
            CanonicalEvent::PrCreate
        } else if is_commit(&tokens) {
            CanonicalEvent::Commit
        } else if is_schema_migration(&tokens) {
            CanonicalEvent::SchemaMigration
        } else if is_dependency_change(&tokens) {
            CanonicalEvent::DependencyChange
        } else if is_test_run(&tokens) {
            CanonicalEvent::TestRun
        } else if is_build(&tokens) {
            CanonicalEvent::Build
        } else if is_file_delete(&tokens) {
            CanonicalEvent::FileDelete
        } else {
            CanonicalEvent::ShellCommand
        };
        push_event(&mut out, event);
    }
    if out.is_empty() {
        out.push(CanonicalEvent::ShellCommand);
    }
    out
}

fn split_command_segments(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '&' && chars.get(index + 1) == Some(&'&') {
            segments.push(current.clone());
            current.clear();
            index += 2;
            continue;
        }
        if ch == '|' && chars.get(index + 1) == Some(&'|') {
            segments.push(current.clone());
            current.clear();
            index += 2;
            continue;
        }
        if ch == ';' || ch == '\n' {
            segments.push(current.clone());
            current.clear();
            index += 1;
            continue;
        }
        current.push(ch);
        index += 1;
    }
    segments.push(current);
    segments
}

/// Lowercased tokens with env assignments and wrappers (`sudo`, `env`, …)
/// stripped from the front.
fn command_tokens(segment: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for raw in segment.split_whitespace() {
        let token = raw
            .trim_matches(|ch| ch == '\'' || ch == '"')
            .to_lowercase();
        if token.is_empty() {
            continue;
        }
        if tokens.is_empty()
            && token.contains('=')
            && !token.starts_with('-')
            && token.split('=').next().is_some_and(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            })
        {
            continue;
        }
        if tokens.is_empty()
            && matches!(
                token.as_str(),
                "sudo" | "env" | "time" | "command" | "builtin" | "nohup" | "exec"
            )
        {
            continue;
        }
        tokens.push(token);
    }
    tokens
}

fn token_is(tokens: &[String], index: usize, value: &str) -> bool {
    tokens.get(index).is_some_and(|token| token == value)
}

fn git_subcommand(tokens: &[String]) -> Option<String> {
    if !token_is(tokens, 0, "git") {
        return None;
    }
    let mut index = 1;
    while index < tokens.len() {
        let token = &tokens[index];
        if token.starts_with('-') {
            if matches!(
                token.as_str(),
                "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
            ) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        return Some(token.clone());
    }
    None
}

fn is_pr_merge(tokens: &[String]) -> bool {
    (token_is(tokens, 0, "gh") && token_is(tokens, 1, "pr") && token_is(tokens, 2, "merge"))
        || (token_is(tokens, 0, "glab")
            && token_is(tokens, 1, "mr")
            && token_is(tokens, 2, "merge"))
        || (token_is(tokens, 0, "hub") && token_is(tokens, 1, "merge"))
}

fn is_pr_create(tokens: &[String]) -> bool {
    (token_is(tokens, 0, "gh") && token_is(tokens, 1, "pr") && token_is(tokens, 2, "create"))
        || (token_is(tokens, 0, "glab")
            && token_is(tokens, 1, "mr")
            && token_is(tokens, 2, "create"))
        || (token_is(tokens, 0, "hub") && token_is(tokens, 1, "pull-request"))
}

fn is_commit(tokens: &[String]) -> bool {
    matches!(
        git_subcommand(tokens).as_deref(),
        Some("commit" | "cherry-pick" | "revert" | "merge")
    ) || (token_is(tokens, 0, "hg") && token_is(tokens, 1, "commit"))
}

fn is_schema_migration(tokens: &[String]) -> bool {
    let first = tokens.first().map(String::as_str).unwrap_or("");
    let second = tokens.get(1).map(String::as_str).unwrap_or("");
    let third = tokens.get(2).map(String::as_str).unwrap_or("");
    matches!(first, "migrate")
        || (matches!(
            first,
            "alembic"
                | "prisma"
                | "diesel"
                | "sqlx"
                | "flyway"
                | "liquibase"
                | "dbmate"
                | "atlas"
                | "goose"
        ) && matches!(
            second,
            "upgrade"
                | "downgrade"
                | "migrate"
                | "migration"
                | "revision"
                | "update"
                | "up"
                | "down"
                | "run"
        ))
        || (matches!(first, "rails" | "rake") && second.contains("db:migrate"))
        || (matches!(first, "python" | "python3") && second == "manage.py" && third == "migrate")
        || (first == "manage.py" && second == "migrate")
        || (matches!(first, "knex" | "sequelize" | "typeorm" | "django-admin")
            && (second.contains("migrate") || third.contains("migrate")))
}

fn is_dependency_change(tokens: &[String]) -> bool {
    let first = tokens.first().map(String::as_str).unwrap_or("");
    let second = tokens.get(1).map(String::as_str).unwrap_or("");
    match first {
        "cargo" => matches!(second, "add" | "remove" | "update"),
        "npm" => matches!(
            second,
            "install" | "i" | "ci" | "add" | "remove" | "uninstall" | "update"
        ),
        "yarn" => matches!(second, "add" | "remove" | "install" | "upgrade"),
        "pnpm" => matches!(second, "add" | "remove" | "install" | "update"),
        "bun" => matches!(second, "add" | "remove" | "install"),
        "pip" | "pip3" => matches!(second, "install" | "uninstall"),
        "poetry" => matches!(second, "add" | "remove" | "install" | "update" | "lock"),
        "uv" => matches!(second, "add" | "remove" | "sync" | "lock"),
        "bundle" => matches!(second, "add" | "install" | "update"),
        "composer" => matches!(second, "require" | "install" | "update"),
        "gem" => matches!(second, "install" | "update"),
        "dotnet" => {
            second == "add" && tokens.get(2).is_some_and(|token| token == "package")
                || second == "restore"
        }
        "go" => {
            second == "get" || (second == "mod" && matches!(third(tokens), "tidy" | "download"))
        }
        "mix" => second == "deps.get",
        "swift" => second == "package" && third(tokens) == "resolve",
        "nuget" => matches!(second, "install" | "restore"),
        "python" | "python3" => second == "-m" && third(tokens) == "pip",
        _ => false,
    }
}

fn third(tokens: &[String]) -> &str {
    tokens.get(2).map(String::as_str).unwrap_or("")
}

fn is_test_run(tokens: &[String]) -> bool {
    let first = tokens.first().map(String::as_str).unwrap_or("");
    let second = tokens.get(1).map(String::as_str).unwrap_or("");
    let joined = tokens.join(" ");
    match first {
        "cargo" => matches!(second, "test" | "nextest" | "bench"),
        "npm" | "pnpm" | "bun" => {
            second == "test" || (second == "run" && third(tokens).starts_with("test"))
        }
        "yarn" => second == "test" || (second == "run" && third(tokens).starts_with("test")),
        "npx" => matches!(second, "jest" | "vitest" | "playwright" | "mocha" | "ava"),
        "jest" | "vitest" | "pytest" | "py.test" | "ctest" | "phpunit" | "rspec" | "ava" => true,
        "python" | "python3" => second == "-m" && matches!(third(tokens), "pytest" | "unittest"),
        "go" => second == "test",
        "dotnet" => second == "test",
        "mvn" | "mvnw" => matches!(second, "test" | "verify"),
        "gradle" | "gradlew" => second == "test",
        "make" | "just" => second == "test" || second.starts_with("test"),
        "mix" => second == "test",
        "swift" => second == "test",
        "flutter" => second == "test",
        "./gradlew" | "./mvnw" => matches!(second, "test" | "verify"),
        _ => joined.starts_with("playwright test") || joined.starts_with("go test"),
    }
}

fn is_build(tokens: &[String]) -> bool {
    let first = tokens.first().map(String::as_str).unwrap_or("");
    let second = tokens.get(1).map(String::as_str).unwrap_or("");
    match first {
        "cargo" => matches!(second, "build" | "check" | "clippy" | "fmt"),
        "npm" | "pnpm" | "bun" => {
            second == "build" || (second == "run" && matches!(third(tokens), "build" | "lint"))
        }
        "yarn" => {
            second == "build" || (second == "run" && matches!(third(tokens), "build" | "lint"))
        }
        "tsc" | "vite" | "webpack" | "rollup" | "esbuild" | "ninja" | "gcc" | "clang" | "rustc"
        | "eslint" | "ruff" | "mypy" | "pylint" | "golangci-lint" | "rubocop" | "make"
        | "cmake" => true,
        "go" => matches!(second, "build" | "vet"),
        "dotnet" => matches!(second, "build" | "publish"),
        "mvn" | "mvnw" => matches!(second, "package" | "compile"),
        "gradle" | "gradlew" => matches!(second, "build" | "assemble"),
        "swift" => second == "build",
        "flutter" => second == "build",
        _ => false,
    }
}

fn is_file_delete(tokens: &[String]) -> bool {
    let first = tokens.first().map(String::as_str).unwrap_or("");
    matches!(
        first,
        "rm" | "del" | "erase" | "rmdir" | "rd" | "unlink" | "remove-item"
    ) || matches!(git_subcommand(tokens).as_deref(), Some("rm"))
        || tokens.iter().any(|token| token == "-delete")
}

/// Classifies a path by the artifact it represents. Only called once a write
/// has been detected, so a read of `Cargo.toml` is not a dependency change.
pub fn path_signal(path: &str) -> Option<CanonicalEvent> {
    let lower = path.replace('\\', "/").to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if is_schema_path(&lower, name) {
        return Some(CanonicalEvent::SchemaMigration);
    }
    if is_dependency_path(name) {
        return Some(CanonicalEvent::DependencyChange);
    }
    if is_config_path(&lower, name) {
        return Some(CanonicalEvent::ConfigChange);
    }
    None
}

fn is_schema_path(lower: &str, name: &str) -> bool {
    lower.contains("/migrations/")
        || lower.starts_with("migrations/")
        || lower.contains("/migration/")
        || lower.contains("/db/migrate/")
        || lower.contains("/alembic/")
        || lower.contains("/flyway/")
        || lower.contains("/liquibase/")
        || lower.contains("/drizzle/")
        || lower.contains("migration_")
        || name == "schema.sql"
        || name == "schema.prisma"
        || (name.ends_with(".sql")
            && (lower.contains("/db/") || lower.contains("/sql/") || lower.contains("migrat")))
}

fn is_dependency_path(name: &str) -> bool {
    matches!(
        name,
        "cargo.toml"
            | "cargo.lock"
            | "package.json"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "pnpm-lock.yaml"
            | "pnpm-workspace.yaml"
            | "yarn.lock"
            | "bun.lockb"
            | "bun.lock"
            | "pyproject.toml"
            | "poetry.lock"
            | "pipfile"
            | "pipfile.lock"
            | "go.mod"
            | "go.sum"
            | "gemfile"
            | "gemfile.lock"
            | "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "gradle.properties"
            | "composer.json"
            | "composer.lock"
            | "packages.config"
            | "directory.packages.props"
            | "packages.lock.json"
            | "pubspec.yaml"
            | "pubspec.lock"
            | "mix.exs"
            | "mix.lock"
            | "package.swift"
            | "package.resolved"
            | "vcpkg.json"
            | "conanfile.txt"
            | "conanfile.py"
    ) || (name.starts_with("requirements") && name.ends_with(".txt"))
}

fn is_config_path(lower: &str, name: &str) -> bool {
    lower.contains(".github/workflows/")
        || lower.contains(".gitlab-ci")
        || lower.contains(".circleci/")
        || lower.contains(".buildkite/")
        || lower.contains(".azure-pipelines")
        || name == "jenkinsfile"
        || name == "dockerfile"
        || name.starts_with("dockerfile.")
        || name.starts_with("docker-compose")
        || name == "tsconfig.json"
        || name == "jsconfig.json"
        || name.starts_with("vite.config.")
        || name.starts_with("webpack.config.")
        || name.starts_with("rollup.config.")
        || name.starts_with("esbuild.config.")
        || name.starts_with("eslint.config.")
        || name.starts_with(".eslintrc")
        || name.starts_with(".prettierrc")
        || name.starts_with(".stylelintrc")
        || name == "rustfmt.toml"
        || name == "clippy.toml"
        || name == "opencode.json"
        || name == "opencode.jsonc"
        || name == "settings.json"
        || name == ".editorconfig"
        || name == ".npmrc"
        || name.starts_with(".yarnrc")
        || name.starts_with(".env")
        || lower.contains(".cargo/config.")
        || (lower.contains("/config/")
            && (name.ends_with(".yaml")
                || name.ends_with(".yml")
                || name.ends_with(".toml")
                || name.ends_with(".json")
                || name.ends_with(".ini")
                || name.ends_with(".conf")))
        || name.ends_with(".ini")
        || name.ends_with(".cfg")
        || name.ends_with(".conf")
        || name == "makefile"
        || name == "justfile"
        || name == "taskfile.yml"
        || name == "procfile"
        || name == "nginx.conf"
        || name == "caddyfile"
}

/// Last-resort name classification for tools that expose no path/command.
fn classify_name(name: &str) -> Option<CanonicalEvent> {
    let lower = name.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let exact = |needle: &str| tokens.contains(&needle);
    let part = |needle: &str| tokens.iter().any(|token| token.contains(needle));
    if (exact("pr") || (exact("pull") && exact("request")) || exact("mr")) && exact("merge") {
        return Some(CanonicalEvent::PrMerge);
    }
    if exact("pr") || (exact("pull") && exact("request")) || exact("mr") {
        return Some(CanonicalEvent::PrCreate);
    }
    if exact("commit") {
        return Some(CanonicalEvent::Commit);
    }
    if part("migrat") || exact("schema") {
        return Some(CanonicalEvent::SchemaMigration);
    }
    if exact("install") || part("dependenc") || exact("deps") || exact("package") {
        return Some(CanonicalEvent::DependencyChange);
    }
    if exact("config") || exact("settings") {
        return Some(CanonicalEvent::ConfigChange);
    }
    if exact("test")
        || exact("tests")
        || exact("testing")
        || exact("spec")
        || exact("jest")
        || exact("pytest")
        || exact("nextest")
    {
        return Some(CanonicalEvent::TestRun);
    }
    if exact("build") || exact("compile") || exact("lint") || exact("check") || exact("clippy") {
        return Some(CanonicalEvent::Build);
    }
    if exact("create") && (exact("file") || exact("path")) {
        return Some(CanonicalEvent::FileCreate);
    }
    if (exact("delete") || exact("remove") || exact("unlink")) && (exact("file") || exact("path")) {
        return Some(CanonicalEvent::FileDelete);
    }
    if exact("edit")
        || exact("write")
        || exact("patch")
        || exact("replace")
        || exact("insert")
        || exact("apply_patch")
    {
        return Some(CanonicalEvent::FileEdit);
    }
    if exact("delete") || exact("remove") || exact("unlink") {
        return Some(CanonicalEvent::FileDelete);
    }
    if exact("shell") || exact("bash") || exact("exec") || exact("terminal") || exact("command") {
        return Some(CanonicalEvent::ShellCommand);
    }
    None
}

/// Multilingual correction markers (defaults, not a regex gate). They are
/// hints for the fast path only: in `full`/`hybrid` the digest is captured
/// regardless.
const USER_CORRECTION_MARKERS: [&str; 20] = [
    "no,",
    "actually",
    "instead",
    "wrong",
    "not like that",
    "that's not",
    "that is not",
    "i meant",
    "i mean",
    "not what i",
    "don't do",
    "do not do",
    "non così",
    "sbagliato",
    "correggi",
    "non intendevo",
    "intendevo",
    "invece",
    "piuttosto",
    "non va bene",
];

fn user_signals(text: &str, policy: &CapturePolicy) -> Vec<CanonicalEvent> {
    let lower = text.to_lowercase();
    let mut out = Vec::new();
    if policy
        .keywords
        .iter()
        .any(|keyword| lower.contains(&keyword.to_lowercase()))
    {
        out.push(CanonicalEvent::ExplicitIntent);
    }
    if USER_CORRECTION_MARKERS
        .iter()
        .any(|needle| lower.contains(needle))
    {
        out.push(CanonicalEvent::UserCorrection);
    }
    out
}

fn collect_paths(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => {
            if looks_like_path(s) {
                out.push(s.trim().to_string());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_paths(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                let lower = key.to_lowercase();
                if matches!(
                    lower.as_str(),
                    "path" | "file" | "file_path" | "filepath" | "files" | "paths" | "target"
                ) {
                    collect_paths(value, out);
                }
            }
        }
        _ => {}
    }
}

fn looks_like_path(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.chars().count() <= MAX_PATH_CHARS
        && !value.contains('\n')
        && (value.contains('/') || value.contains('\\') || value.contains('.'))
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-12 T1.1 — repo snapshot normalization + digest parsing
// ─────────────────────────────────────────────────────────────────────────

/// Normalizes a repo snapshot into the flat, scalar-only shape accepted by
/// `details` (arrays of strings, no nested objects). Unknown fields are
/// dropped; every field is bounded; a malformed value returns `None`.
pub fn normalize_repo_state(raw: &serde_json::Value) -> Option<serde_json::Value> {
    let map = raw.as_object()?;
    let available = map
        .get("available")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let coverage = bounded_field(
        map.get("coverage").and_then(serde_json::Value::as_str),
        32,
        if available { "git" } else { "transcript_only" },
    );
    let root = bounded_field(
        map.get("root").and_then(serde_json::Value::as_str),
        MAX_REPO_PATH_CHARS,
        "",
    );
    let branch = bounded_field(
        map.get("branch").and_then(serde_json::Value::as_str),
        128,
        "",
    );
    let head = bounded_field(map.get("head").and_then(serde_json::Value::as_str), 64, "");
    let base_head = bounded_field(
        map.get("base_head").and_then(serde_json::Value::as_str),
        64,
        "",
    );
    let dirty = map
        .get("dirty")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let (files, files_truncated) =
        normalize_file_array(map.get("files"), MAX_REPO_FILES, MAX_REPO_PATH_CHARS);
    let (mut paths, paths_truncated) =
        normalize_string_array(map.get("paths"), MAX_REPO_FILES, MAX_REPO_PATH_CHARS);
    if paths.is_empty() {
        paths = paths_from_files(&files);
    }
    let (commits, commits_truncated) =
        normalize_string_array(map.get("commits"), MAX_REPO_COMMITS, MAX_REPO_COMMIT_CHARS);
    let diff_stat = bounded_field(
        map.get("diff_stat").and_then(serde_json::Value::as_str),
        MAX_REPO_DIFF_CHARS,
        "",
    );
    let mut truncated = map
        .get("truncated")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || files_truncated
        || paths_truncated
        || commits_truncated;
    let mut note = bounded_field(
        map.get("note").and_then(serde_json::Value::as_str),
        MAX_REPO_NOTE_CHARS,
        "",
    );
    if !available && note.is_empty() {
        note = "not a git repository; transcript-only signals (reduced coverage)".to_string();
    }
    if truncated && note.is_empty() {
        note = "repo snapshot truncated at the capture caps".to_string();
    }
    truncated |= note.chars().count() > MAX_REPO_NOTE_CHARS;
    let state = serde_json::json!({
        "available": available,
        "coverage": coverage,
        "root": root,
        "branch": branch,
        "head": head,
        "base_head": base_head,
        "dirty": dirty,
        "files": files,
        "paths": paths,
        "commits": commits,
        "diff_stat": diff_stat,
        "truncated": truncated,
        "note": note,
    });
    Some(bound_repo_state(state))
}

fn bounded_field(value: Option<&str>, max_chars: usize, default: &str) -> String {
    let value = value.unwrap_or(default).trim();
    if value.chars().count() > max_chars {
        value.chars().take(max_chars).collect()
    } else {
        value.to_string()
    }
}

fn normalize_string_array(
    value: Option<&serde_json::Value>,
    cap: usize,
    max_chars: usize,
) -> (Vec<String>, bool) {
    let Some(serde_json::Value::Array(items)) = value else {
        return (Vec::new(), false);
    };
    let mut out = Vec::new();
    let mut truncated = false;
    for item in items {
        let Some(text) = item.as_str() else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if out.len() >= cap {
            truncated = true;
            break;
        }
        if text.chars().count() > max_chars {
            truncated = true;
            continue;
        }
        if !out.iter().any(|existing| existing == text) {
            out.push(text.to_string());
        }
    }
    (out, truncated)
}

/// Like [`normalize_string_array`] but preserves the leading `git status`
/// status columns (`" M path"`, `"?? path"`, `"R  old -> new"`): the first
/// two characters are semantic, so they must not be trimmed away.
fn normalize_file_array(
    value: Option<&serde_json::Value>,
    cap: usize,
    max_chars: usize,
) -> (Vec<String>, bool) {
    let Some(serde_json::Value::Array(items)) = value else {
        return (Vec::new(), false);
    };
    let mut out = Vec::new();
    let mut truncated = false;
    for item in items {
        let Some(text) = item.as_str() else {
            continue;
        };
        let text = text.trim_end();
        if text.trim().is_empty() {
            continue;
        }
        if out.len() >= cap {
            truncated = true;
            break;
        }
        if text.chars().count() > max_chars {
            truncated = true;
            continue;
        }
        if !out.iter().any(|existing| existing == text) {
            out.push(text.to_string());
        }
    }
    (out, truncated)
}

/// Paths out of `git status --porcelain` lines (`"M  path"`, `"R  old -> new"`).
fn paths_from_files(files: &[String]) -> Vec<String> {
    files
        .iter()
        .map(|file| {
            if let Some((_, target)) = file.split_once(" -> ") {
                return target.trim().to_string();
            }
            let chars: Vec<char> = file.chars().collect();
            if chars.len() > 3 && chars[2] == ' ' {
                return chars[3..].iter().collect::<String>().trim().to_string();
            }
            file.trim().to_string()
        })
        .filter(|path| !path.is_empty())
        .collect()
}

/// The changed paths of a normalized repo snapshot (derived from `files`
/// when a caller sent only the display list).
pub fn repo_paths(state: &serde_json::Value) -> Vec<String> {
    let (paths, _) =
        normalize_string_array(state.get("paths"), MAX_REPO_FILES, MAX_REPO_PATH_CHARS);
    if !paths.is_empty() {
        return paths;
    }
    let (files, _) = normalize_file_array(state.get("files"), MAX_REPO_FILES, MAX_REPO_PATH_CHARS);
    paths_from_files(&files)
}

/// The commits created in the session (`"<short-oid> <subject>"` strings).
pub fn repo_commits(state: &serde_json::Value) -> Vec<String> {
    normalize_string_array(
        state.get("commits"),
        MAX_REPO_COMMITS,
        MAX_REPO_COMMIT_CHARS,
    )
    .0
}

/// The canonical events derived from the repo snapshot: one per changed file
/// (create/delete/edit refined by the artifact path) plus `commit`.
pub fn repo_events(state: &serde_json::Value) -> Vec<CanonicalEvent> {
    let (files, _) = normalize_file_array(state.get("files"), MAX_REPO_FILES, MAX_REPO_PATH_CHARS);
    let mut events = Vec::new();
    if files.is_empty() {
        for path in repo_paths(state) {
            push_event(
                &mut events,
                path_signal(&path).unwrap_or(CanonicalEvent::FileEdit),
            );
        }
    } else {
        for file in &files {
            push_event(&mut events, repo_file_event(file));
        }
    }
    if !repo_commits(state).is_empty() {
        push_event(&mut events, CanonicalEvent::Commit);
    }
    events
}

fn repo_file_event(file: &str) -> CanonicalEvent {
    let status: String = file.chars().take(2).collect();
    let path = paths_from_files(&[file.to_string()])
        .into_iter()
        .next()
        .unwrap_or_default();
    if status.starts_with('D') {
        return CanonicalEvent::FileDelete;
    }
    if status.starts_with('A') || status == "??" {
        return CanonicalEvent::FileCreate;
    }
    path_signal(&path).unwrap_or(CanonicalEvent::FileEdit)
}

/// Final global bound: keeps the serialized snapshot under
/// `MAX_REPO_STATE_CHARS` by shrinking the diffstat and then the arrays.
fn bound_repo_state(mut state: serde_json::Value) -> serde_json::Value {
    loop {
        let len = serde_json::to_string(&state)
            .map(|rendered| rendered.chars().count())
            .unwrap_or(0);
        if len <= MAX_REPO_STATE_CHARS {
            return state;
        }
        if let Some(diff) = state
            .get("diff_stat")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        {
            if !diff.is_empty() {
                let keep = (diff.chars().count() / 2).max(16);
                state["diff_stat"] =
                    serde_json::Value::String(truncate_with_suffix(&diff, keep, "[...]"));
                state["truncated"] = serde_json::Value::Bool(true);
                continue;
            }
        }
        let mut popped = false;
        for key in ["files", "paths", "commits"] {
            if let Some(items) = state.get_mut(key).and_then(serde_json::Value::as_array_mut) {
                if !items.is_empty() {
                    items.pop();
                    popped = true;
                    break;
                }
            }
        }
        if !popped {
            return state;
        }
        state["truncated"] = serde_json::Value::Bool(true);
    }
}

/// Reads the bounded `REPO: {json}` line the CLI/digest builder wrote.
pub fn digest_repo_state(digest: &str) -> Option<serde_json::Value> {
    for line in digest.lines() {
        let Some(raw) = line
            .strip_prefix("REPO: ")
            .or_else(|| line.strip_prefix("REPO:"))
        else {
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        return serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|value| normalize_repo_state(&value));
    }
    None
}

fn repo_state_string(state: &Option<serde_json::Value>, key: &str) -> String {
    state
        .as_ref()
        .and_then(|state| state.get(key))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn digest_tool_calls(digest: &str) -> Option<u32> {
    digest.lines().find_map(|line| {
        line.strip_prefix("TOOL_CALLS:")
            .and_then(|raw| raw.trim().parse::<u32>().ok())
    })
}

fn digest_completed(digest: &str) -> Option<bool> {
    digest.lines().find_map(|line| {
        let raw = line.strip_prefix("COMPLETED:")?.trim();
        match raw {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    })
}

fn digest_events(digest: &str) -> Vec<String> {
    let Some(line) = digest.lines().find(|line| line.starts_with("EVENTS:")) else {
        return Vec::new();
    };
    line.trim_start_matches("EVENTS:")
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "-")
        .map(str::to_lowercase)
        .collect()
}

fn select_turns<'a>(turns: &'a [&'a SessionEvent], max: usize) -> (Vec<&'a SessionEvent>, usize) {
    if turns.len() <= max {
        return (turns.to_vec(), 0);
    }
    if max <= 2 {
        return (turns[turns.len() - max..].to_vec(), turns.len() - max);
    }
    let mut selected = Vec::with_capacity(max);
    selected.extend_from_slice(&turns[..2]);
    let tail = max - 2;
    selected.extend_from_slice(&turns[turns.len() - tail..]);
    (selected, turns.len() - max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fake_ai, obj, rows_of, FakeDb};
    use std::sync::Arc;

    fn citation(
        source_id: &str,
        kind: &str,
        path: &str,
        commit: &str,
        score: f64,
        excerpt: &str,
    ) -> AgenticCitation {
        AgenticCitation {
            citation_id: "S1".to_string(),
            source_id: source_id.to_string(),
            source_kind: kind.to_string(),
            path: path.to_string(),
            commit_hash: commit.to_string(),
            score,
            excerpt: excerpt.to_string(),
        }
    }

    #[test]
    fn capture_observation_renders_evidence_block() {
        let citations = vec![
            citation(
                "file_chunk:abc",
                "file_chunk",
                "src/retry.rs",
                "abc1234",
                0.87,
                "fn retry(...)",
            ),
            citation("memory:mem_1", "memory", "", "", 0.72, "team truth"),
        ];
        let content = render_capture_content("observed the retry loop", &citations);
        assert!(content.starts_with("observed the retry loop\n\nEVIDENCE:\n"));
        assert!(content.contains("EVIDENCE:"));
        for citation in &citations {
            assert!(content.contains(&citation.source_id), "{content}");
        }
        assert!(content.contains("src/retry.rs @ abc1234 score=0.87"));
        assert!(content.contains("excerpt=\"fn retry(...)\""));
        assert!(content.contains("- [memory] score=0.72 id=memory:mem_1 excerpt=\"team truth\""));
        // citation_id is ask-local: never saved.
        assert!(!content.contains("[S1]"), "{content}");
    }

    #[test]
    fn capture_observation_without_citations_is_unchanged() {
        assert_eq!(render_capture_content("plain text", &[]), "plain text");
        assert_eq!(
            render_capture_content("plain text", &[AgenticCitation::default()]),
            "plain text",
            "unidentifiable citations leave the text byte-identical"
        );
    }

    #[test]
    fn capture_observation_rejects_invalid_citations_json() {
        assert!(parse_citations_json("").expect("empty is fine").is_empty());
        assert!(parse_citations_json("   ")
            .expect("blank is fine")
            .is_empty());
        let err = parse_citations_json("{not json").expect_err("broken JSON rejected");
        assert!(err.starts_with("invalid citations_json:"), "{err}");
    }

    #[test]
    fn capture_observation_caps_evidence_at_20() {
        let citations: Vec<AgenticCitation> = (1..=25)
            .map(|i| {
                citation(
                    &format!("file_chunk:{i}"),
                    "file_chunk",
                    &format!("src/f{i}.rs"),
                    "",
                    0.5,
                    "e",
                )
            })
            .collect();
        let content = render_capture_content("text", &citations);
        assert_eq!(content.matches("- [").count(), CAPTURE_EVIDENCE_MAX_ENTRIES);
        assert!(content.contains("src/f20.rs"));
        assert!(!content.contains("src/f21.rs"));
    }

    #[tokio::test]
    async fn capture_observation_does_not_create_extra_memory_rows() {
        let fake = Arc::new(FakeDb::default());
        let service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        let params = CaptureObservationParams {
            project_name: "repo:⟨proj⟩".to_string(),
            text: "observed".to_string(),
            citations: vec![
                citation("file_chunk:a", "file_chunk", "src/a.rs", "", 0.8, "one"),
                citation("memory:m1", "memory", "", "", 0.7, "two"),
            ],
            ..Default::default()
        };
        let id = service
            .capture_observation(&crate::ActorContext::LOCAL, &params)
            .await
            .expect("capture");
        assert!(id.starts_with("memory:"));
        let calls = fake.smart_calls.lock().unwrap().clone();
        let creates = calls
            .iter()
            .filter(|sql| sql.contains("CREATE memory:"))
            .count();
        assert_eq!(creates, 1, "exactly one memory row per capture: {calls:?}");
    }

    #[test]
    fn capture_observation_escapes_evidence_fields() {
        let citations = vec![
            citation(
                "file_chunk:a\"b\\c",
                "file_chunk",
                "src/we\"ird\\path.rs",
                "abc1234",
                0.5,
                "he said \"hi\" and C:\\tmp\\x",
            ),
            citation(
                "file_chunk:tab\tid",
                "file_chunk",
                "src/tab.rs",
                "",
                0.5,
                "e",
            ),
        ];
        let content = render_capture_content("text", &citations);
        assert!(
            content.contains(r#"excerpt="he said \"hi\" and C:\\tmp\\x""#),
            "{content}"
        );
        assert!(content.contains(r#"id=file_chunk:a\"b\\c"#), "{content}");
        assert!(content.contains(r#"src/we\"ird\\path.rs"#), "{content}");
        assert!(
            content.contains(r"id=file_chunk:tab\tid"),
            "control characters are escaped: {content}"
        );
        // The block stays one line per evidence entry.
        let evidence = content.split("EVIDENCE:\n").nth(1).expect("evidence block");
        assert_eq!(evidence.lines().count(), 2, "{content}");
        assert!(!evidence.contains('\t'), "{content}");
    }

    #[test]
    fn capture_observation_evidence_excerpt_is_bounded() {
        let long = "y".repeat(300);
        let citations = vec![citation(
            "file_chunk:a",
            "file_chunk",
            "src/a.rs",
            "",
            0.5,
            &long,
        )];
        let content = render_capture_content("text", &citations);
        let truncated = format!("{}...", "y".repeat(CAPTURE_EVIDENCE_EXCERPT_RUNES));
        assert!(
            content.contains(&format!("excerpt=\"{truncated}\"")),
            "{content}"
        );
        assert!(
            !content.contains(&"y".repeat(CAPTURE_EVIDENCE_EXCERPT_RUNES + 1)),
            "truncated at the cap: {content}"
        );
    }

    // ── WQ-12 T0.2: session capture ─────────────────────────────────────

    fn session_policy(mode: &str) -> CapturePolicy {
        CapturePolicy::from_config(&ibis_core::config::MemoryCaptureConfig {
            mode: mode.to_string(),
            ..Default::default()
        })
    }

    fn canonical_transcript() -> &'static str {
        r#"{"type":"session","session_id":"sess-1","harness":"synthetic","project":"ibis"}
{"type":"user","text":"From now on, never retry a write after a transaction conflict more than 3 times."}
{"type":"assistant","text":"Understood."}
{"type":"tool","name":"edit_file","input":{"path":"crates/ibis-db/src/exec.rs"},"output":{"ok":true}}
{"type":"tool","name":"run_tests","input":{"command":"cargo test -p ibis-db"},"output":{"exit_code":0}}
{"type":"end","completed":true}"#
    }

    #[test]
    fn parse_transcript_rejects_bad_lines() {
        let events = parse_transcript_jsonl(canonical_transcript()).expect("canonical transcript");
        assert_eq!(events.len(), 6);
        assert!(matches!(events[0], SessionEvent::Session { .. }));
        assert!(matches!(events[1], SessionEvent::User { .. }));
        assert!(matches!(events[5], SessionEvent::End { completed: true }));

        let err = parse_transcript_jsonl("{\"type\":\"user\",\"text\":\"ok\"}\nnot json")
            .expect_err("broken line rejected");
        assert!(err.contains("invalid transcript line 2"), "{err}");
        assert!(parse_transcript_jsonl("")
            .expect_err("empty rejected")
            .contains("empty"));
    }

    #[test]
    fn build_session_digest_bounds_turns_files_and_signals() {
        let events = parse_transcript_jsonl(canonical_transcript()).expect("transcript");
        let digest = build_session_digest(&events, &session_policy("hybrid"), "7").expect("digest");
        assert!(digest.text.contains("SESSION: sess-1"), "{}", digest.text);
        assert!(digest.text.contains("HARNESS: synthetic"));
        assert!(digest.text.contains("TURN: 7"));
        assert!(digest.text.contains("COMPLETED: true"));
        assert!(digest.text.contains("crates/ibis-db/src/exec.rs"));
        assert!(digest.text.contains("[tool:edit_file]"));
        assert!(digest.text.contains("[tool:run_tests]"));
        assert!(digest.tool_events.contains(&"file_edit".to_string()));
        assert!(digest.tool_events.contains(&"test_run".to_string()));
        assert!(digest.tool_events.contains(&"explicit_intent".to_string()));
        assert!(digest
            .files_touched
            .contains(&"crates/ibis-db/src/exec.rs".to_string()));
        assert!(digest.text.chars().count() <= digest_policy_cap(&session_policy("hybrid")));
    }

    fn digest_policy_cap(policy: &CapturePolicy) -> usize {
        policy.max_delta_chars
    }

    #[test]
    fn build_session_digest_keeps_first_and_last_turns() {
        let mut events = Vec::new();
        events.push(SessionEvent::Session {
            session_id: "s".into(),
            harness: "synthetic".into(),
            project: None,
        });
        for index in 0..10 {
            events.push(SessionEvent::User {
                text: format!("turn {index}"),
            });
        }
        events.push(SessionEvent::End { completed: true });
        let policy = CapturePolicy::from_config(&ibis_core::config::MemoryCaptureConfig {
            mode: "hybrid".into(),
            max_turns: 4,
            ..Default::default()
        });
        let digest = build_session_digest(&events, &policy, "0").expect("digest");
        assert!(digest.text.contains("turn 0"), "{}", digest.text);
        assert!(digest.text.contains("turn 1"));
        assert!(digest.text.contains("turn 8"));
        assert!(digest.text.contains("turn 9"));
        assert!(!digest.text.contains("turn 4"), "{}", digest.text);
        assert!(digest.text.contains("6 earlier event(s) omitted"));
    }

    #[test]
    fn build_session_digest_redacts_and_caps() {
        let events = vec![
            SessionEvent::Session {
                session_id: "s".into(),
                harness: "synthetic".into(),
                project: None,
            },
            SessionEvent::Tool {
                name: "run_tests".into(),
                input: Some(serde_json::json!({
                    "command": "OPENAI_API_KEY=sk-1234567890abcdefghijkl cargo test"
                })),
                output: None,
            },
            SessionEvent::End { completed: false },
        ];
        let policy = CapturePolicy::from_config(&ibis_core::config::MemoryCaptureConfig {
            mode: "hybrid".into(),
            max_delta_chars: 512,
            ..Default::default()
        });
        let digest = build_session_digest(&events, &policy, "0").expect("digest");
        assert!(digest.redactions > 0);
        assert!(!digest.text.contains("sk-1234567890abcdefghijkl"));
        assert!(digest.text.contains("[REDACTED:api_key]"));
        assert!(digest.text.chars().count() <= 512);
        assert!(!digest.completed);
    }

    #[tokio::test]
    async fn capture_session_delta_disabled_is_a_noop() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = session_policy("off");
        let outcome = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    session_id: "s".into(),
                    digest: "digest".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("disabled capture");
        assert!(outcome.disabled);
        assert!(
            fake.calls().is_empty(),
            "disabled mode must not touch the DB"
        );
    }

    #[tokio::test]
    async fn capture_session_delta_personal_requires_an_owner() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake), Some(fake_ai()));
        service.capture = session_policy("hybrid");
        let err = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    session_id: "s".into(),
                    digest: "digest".into(),
                    visibility: "personal".into(),
                    ..Default::default()
                },
            )
            .await
            .expect_err("personal without owner");
        assert!(err.to_string().contains("owner"), "{err}");
    }

    #[tokio::test]
    async fn capture_session_delta_creates_one_redacted_row() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = session_policy("hybrid");
        let outcome = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    harness: "synthetic".into(),
                    session_id: "sess-1".into(),
                    turn_id: "7".into(),
                    digest: "SESSION: sess-1\nOPENAI_API_KEY=sk-1234567890abcdefghijkl".into(),
                    files_touched: vec!["src/a.rs".into()],
                    tool_events: vec!["file_edit".into(), "bogus".into()],
                    completed: true,
                    source: "tool".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("capture");
        assert!(!outcome.duplicate);
        assert!(!outcome.disabled);
        assert!(outcome.redactions > 0);
        assert_eq!(outcome.capture_hash.len(), 64);
        let calls = fake.smart_calls.lock().unwrap().clone();
        let creates = calls
            .iter()
            .filter(|sql| sql.contains("CREATE memory:"))
            .count();
        assert_eq!(creates, 1, "exactly one row: {calls:?}");
        let vars = fake.smart_vars.lock().unwrap().clone();
        let content = vars
            .iter()
            .find_map(|vars| vars.get("content"))
            .map(crate::rows::scalar_string)
            .unwrap_or_default();
        assert!(content.contains("[REDACTED:api_key]"), "{content}");
        assert!(!content.contains("sk-1234567890abcdefghijkl"), "{content}");
        let mut details = String::new();
        for vars in &vars {
            for (key, value) in vars {
                if key.starts_with("det_") {
                    details.push_str(&crate::rows::scalar_string(value));
                    details.push(' ');
                }
            }
        }
        assert!(details.contains("session_delta"), "{details}");
        assert!(details.contains(&outcome.capture_hash), "{details}");
        assert!(details.contains("synthetic"), "{details}");
    }

    #[tokio::test]
    async fn capture_session_delta_replay_is_a_duplicate() {
        let fake = Arc::new(FakeDb::new(vec![(
            "details.capture_hash",
            rows_of(vec![obj(vec![("id", Value::from_t("memory:existing"))])]),
        )]));
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = session_policy("hybrid");
        let outcome = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    session_id: "sess-1".into(),
                    digest: "same digest".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("replay");
        assert!(outcome.duplicate);
        assert_eq!(outcome.id, "memory:existing");
        let calls = fake.calls();
        assert!(
            !calls.iter().any(|sql| sql.contains("CREATE memory:")),
            "a replay must not create a second row: {calls:?}"
        );
    }

    #[tokio::test]
    async fn capture_session_delta_caps_the_digest() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = CapturePolicy::from_config(&ibis_core::config::MemoryCaptureConfig {
            mode: "hybrid".into(),
            max_delta_chars: 300,
            ..Default::default()
        });
        service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    session_id: "sess-1".into(),
                    digest: "x".repeat(5_000),
                    ..Default::default()
                },
            )
            .await
            .expect("capture");
        let vars = fake.smart_vars.lock().unwrap().clone();
        let content = vars
            .iter()
            .find_map(|vars| vars.get("content"))
            .map(crate::rows::scalar_string)
            .unwrap_or_default();
        assert!(
            content.chars().count() <= 300,
            "{}",
            content.chars().count()
        );
        assert!(content.ends_with("[... truncated ...]"), "{content}");
    }

    #[test]
    fn observation_details_accept_the_session_capture_shape() {
        let details = serde_json::json!({
            "capture": "session_delta",
            "capture_hash": "abc",
            "harness": "synthetic",
        });
        assert!(crate::memory::details::validate_memory_details("observation", &details).is_ok());
        let missing = serde_json::json!({"capture": "session_delta"});
        assert!(crate::memory::details::validate_memory_details("observation", &missing).is_err());
    }

    // ── WQ-12 T1.1: semantic signals + repo state + fast/slow queue ──────

    fn events_of(
        name: &str,
        input: serde_json::Value,
        output: Option<serde_json::Value>,
    ) -> Vec<CanonicalEvent> {
        classify_tool(name, Some(&input), output.as_ref())
    }

    #[test]
    fn semantic_classifier_reads_behaviour_not_tool_names() {
        // Unknown tool names: the path/command/output still classify them.
        assert_eq!(
            events_of(
                "mystery_writer",
                serde_json::json!({"file_path": "src/a.rs", "content": "fn a() {}"}),
                Some(serde_json::json!({"ok": true})),
            ),
            vec![CanonicalEvent::FileEdit]
        );
        assert_eq!(
            events_of(
                "mystery_create",
                serde_json::json!({"path": "src/new.rs", "create": true}),
                None,
            ),
            vec![CanonicalEvent::FileCreate]
        );
        assert_eq!(
            events_of(
                "mystery_rm",
                serde_json::json!({"path": "src/old.rs", "command": "rm"}),
                None,
            ),
            vec![CanonicalEvent::FileDelete]
        );
        assert_eq!(
            events_of(
                "mystery_run",
                serde_json::json!({"command": "cargo test -p ibis-db"}),
                Some(serde_json::json!({"exit_code": 0})),
            ),
            vec![CanonicalEvent::TestRun]
        );
        assert_eq!(
            events_of(
                "mystery_build",
                serde_json::json!({"command": "cargo clippy --all-targets"}),
                None,
            ),
            vec![CanonicalEvent::Build]
        );
        assert_eq!(
            events_of(
                "mystery_commit",
                serde_json::json!({"command": "git commit -m 'feat: x'"}),
                None,
            ),
            vec![CanonicalEvent::Commit]
        );
        assert_eq!(
            events_of(
                "mystery_pr",
                serde_json::json!({"command": "gh pr create --fill"}),
                None,
            ),
            vec![CanonicalEvent::PrCreate]
        );
        assert_eq!(
            events_of(
                "mystery_pr_merge",
                serde_json::json!({"command": "gh pr merge --squash"}),
                None,
            ),
            vec![CanonicalEvent::PrMerge]
        );
        assert_eq!(
            events_of(
                "mystery_dep",
                serde_json::json!({"command": "npm install --save left-pad"}),
                None,
            ),
            vec![CanonicalEvent::DependencyChange]
        );
        assert_eq!(
            events_of(
                "mystery_mig",
                serde_json::json!({"command": "alembic upgrade head"}),
                None,
            ),
            vec![CanonicalEvent::SchemaMigration]
        );
        // Manifest/config/schema paths refine a file write.
        assert_eq!(
            events_of(
                "mystery_manifest",
                serde_json::json!({"path": "Cargo.toml", "content": "[dependencies]"}),
                None,
            ),
            vec![CanonicalEvent::DependencyChange]
        );
        assert_eq!(
            events_of(
                "mystery_cfg",
                serde_json::json!({"path": ".github/workflows/ci.yml", "content": "on: push"}),
                None,
            ),
            vec![CanonicalEvent::ConfigChange]
        );
        assert_eq!(
            events_of(
                "mystery_schema",
                serde_json::json!({"path": "migrations/001_init.sql", "content": "create table"}),
                None,
            ),
            vec![CanonicalEvent::SchemaMigration]
        );
        // Read-only paths/actions must not become file writes.
        assert!(events_of(
            "mystery_read",
            serde_json::json!({"path": "Cargo.toml"}),
            Some(serde_json::json!({"content": "[dependencies]"})),
        )
        .is_empty());
        assert!(events_of(
            "str_replace_editor",
            serde_json::json!({"command": "view", "path": "src/a.rs"}),
            None,
        )
        .is_empty());
        assert_eq!(
            events_of(
                "str_replace_editor",
                serde_json::json!({
                    "command": "str_replace",
                    "path": "src/a.rs",
                    "old_string": "a",
                    "new_string": "b"
                }),
                None,
            ),
            vec![CanonicalEvent::FileEdit]
        );
    }

    #[test]
    fn semantic_classifier_handles_compound_commands() {
        assert_eq!(
            events_of(
                "unknown_terminal",
                serde_json::json!({"command": "rm -rf target && cargo build && git commit -m x"}),
                None,
            ),
            vec![
                CanonicalEvent::FileDelete,
                CanonicalEvent::Build,
                CanonicalEvent::Commit
            ]
        );
    }

    #[test]
    fn user_signals_detect_corrections_and_intent() {
        let policy = session_policy("hybrid");
        let correction = user_signals("No, actually use the other API instead.", &policy);
        assert!(correction.contains(&CanonicalEvent::UserCorrection));
        let intent = user_signals("From now on, never retry a write.", &policy);
        assert!(intent.contains(&CanonicalEvent::ExplicitIntent));
    }

    #[test]
    fn build_session_digest_renders_tool_calls_and_repo_state() {
        let events = vec![
            SessionEvent::Session {
                session_id: "s".into(),
                harness: "synthetic".into(),
                project: None,
            },
            SessionEvent::User {
                text: "fix the retry".into(),
            },
            SessionEvent::Tool {
                name: "brand_new_terminal".into(),
                input: Some(serde_json::json!({"command": "cargo test -p ibis-db"})),
                output: Some(serde_json::json!({"exit_code": 0})),
            },
            SessionEvent::Repo {
                state: serde_json::json!({
                    "available": true,
                    "coverage": "git",
                    "branch": "main",
                    "head": "abc1234",
                    "base_head": "def5678",
                    "dirty": true,
                    "files": [" M Cargo.toml", "?? src/new.rs"],
                    "paths": ["Cargo.toml", "src/new.rs"],
                    "commits": ["abc1234 add dependency"],
                    "diff_stat": " Cargo.toml | 1 +",
                    "truncated": false,
                    "note": ""
                }),
            },
            SessionEvent::End { completed: true },
        ];
        let digest = build_session_digest(&events, &session_policy("hybrid"), "0").expect("digest");
        assert!(digest.text.contains("TOOL_CALLS: 1"), "{}", digest.text);
        assert!(digest.text.contains("REPO: "), "{}", digest.text);
        assert_eq!(
            path_signal("Cargo.toml"),
            Some(CanonicalEvent::DependencyChange)
        );
        assert_eq!(
            repo_file_event(" M Cargo.toml"),
            CanonicalEvent::DependencyChange
        );
        assert!(digest.tool_events.contains(&"test_run".to_string()));
        assert!(digest
            .tool_events
            .contains(&"dependency_change".to_string()));
        assert!(digest.tool_events.contains(&"file_create".to_string()));
        assert!(digest.tool_events.contains(&"commit".to_string()));
        assert!(digest.files_touched.contains(&"Cargo.toml".to_string()));
        assert!(digest.files_touched.contains(&"src/new.rs".to_string()));
        assert_eq!(digest.tool_calls, 1);
        assert!(digest.repo_state.is_some());
        let parsed = digest_repo_state(&digest.text).expect("parsed repo state");
        assert_eq!(parsed["branch"], serde_json::json!("main"));
    }

    #[test]
    fn repo_state_fixtures_pin_the_contract() {
        let root = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../evaluations/memory_capture/repo_state"
        );
        let read = |name: &str| {
            let raw = std::fs::read_to_string(format!("{root}/{name}"))
                .unwrap_or_else(|error| panic!("read fixture {name}: {error}"));
            crate::memory::harness::read_harness_transcript(
                &raw,
                crate::memory::harness::Harness::Unknown,
                "",
                None,
            )
            .unwrap_or_else(|error| panic!("parse fixture {name}: {error}"))
        };

        let session = read("session_with_repo.jsonl");
        let digest =
            build_session_digest(&session.events, &session_policy("hybrid"), "0").expect("digest");
        assert!(digest.text.contains("REPO: "), "{}", digest.text);
        assert!(digest.tool_events.contains(&"test_run".to_string()));
        assert!(digest
            .tool_events
            .contains(&"dependency_change".to_string()));
        assert!(digest.tool_events.contains(&"file_create".to_string()));
        assert!(digest.tool_events.contains(&"commit".to_string()));
        let repo = digest_repo_state(&digest.text).expect("repo state");
        assert_eq!(
            repo["branch"],
            serde_json::json!("wq12-t11-signals-repo-state")
        );
        assert_eq!(repo["commits"].as_array().map(Vec::len), Some(1));

        let unknown = read("session_unknown_tool.jsonl");
        let digest =
            build_session_digest(&unknown.events, &session_policy("hybrid"), "0").expect("digest");
        assert!(
            digest.tool_events.contains(&"test_run".to_string()),
            "an unknown tool with a test command must classify: {:?}",
            digest.tool_events
        );

        let non_git = read("session_non_git.jsonl");
        let digest =
            build_session_digest(&non_git.events, &session_policy("hybrid"), "0").expect("digest");
        let repo = digest_repo_state(&digest.text).expect("repo state");
        assert_eq!(repo["available"], serde_json::json!(false));
        assert_eq!(repo["coverage"], serde_json::json!("transcript_only"));
        assert!(repo["note"]
            .as_str()
            .unwrap_or_default()
            .contains("not a git repository"));
    }

    #[test]
    fn repo_state_normalization_is_flat_bounded_and_fail_open() {
        let files: Vec<String> = (0..100)
            .map(|index| format!(" M src/f{index}.rs"))
            .collect();
        let commits: Vec<String> = (0..100)
            .map(|index| format!("abc{index} subject"))
            .collect();
        let raw = serde_json::json!({
            "available": true,
            "coverage": "git",
            "root": "C:/repo",
            "branch": "main",
            "head": "abc",
            "base_head": "def",
            "dirty": true,
            "files": files,
            "commits": commits,
            "diff_stat": "x".repeat(5_000),
            "note": "n".repeat(1_000),
            "nested": {"ignored": true},
        });
        let normalized = normalize_repo_state(&raw).expect("normalize");
        assert_eq!(normalized["available"], serde_json::json!(true));
        assert!(normalized.get("nested").is_none(), "unknown fields drop");
        assert!(repo_paths(&normalized).len() <= MAX_REPO_FILES);
        assert!(repo_commits(&normalized).len() <= MAX_REPO_COMMITS);
        assert!(normalized["diff_stat"].as_str().unwrap().chars().count() <= MAX_REPO_DIFF_CHARS);
        assert!(
            serde_json::to_string(&normalized).unwrap().chars().count() <= MAX_REPO_STATE_CHARS
        );
        assert!(normalize_repo_state(&serde_json::json!("not an object")).is_none());

        let missing =
            normalize_repo_state(&serde_json::json!({"available": false})).expect("state");
        assert_eq!(missing["coverage"], serde_json::json!("transcript_only"));
        assert!(missing["note"]
            .as_str()
            .unwrap()
            .contains("not a git repository"));
    }

    #[test]
    fn digest_completed_is_read_from_the_header() {
        assert_eq!(digest_completed("COMPLETED: false"), Some(false));
        assert_eq!(digest_completed("COMPLETED: true"), Some(true));
        assert_eq!(digest_completed("SESSION: x"), None);
        assert_eq!(digest_completed("COMPLETED: maybe"), None);
    }

    #[tokio::test]
    async fn aborted_digest_is_queued_in_hybrid() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = session_policy("hybrid");
        let outcome = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    session_id: "sess-aborted".into(),
                    digest: "SESSION: sess-aborted\nCOMPLETED: false\nEVENTS: file_edit".into(),
                    tool_events: vec!["file_edit".into()],
                    // The caller repeats the default; the digest header wins.
                    completed: true,
                    ..Default::default()
                },
            )
            .await
            .expect("capture");
        assert_eq!(outcome.priority, "queued");
        assert!(!outcome.skipped, "hybrid still captures the aborted turn");
    }

    #[test]
    fn digest_repo_state_ignores_malformed_lines() {
        assert!(digest_repo_state("SESSION: s\nREPO: {broken\n---").is_none());
        assert!(digest_repo_state("SESSION: s\n---").is_none());
        let parsed = digest_repo_state(
            "SESSION: s\nREPO: {\"available\":true,\"branch\":\"main\",\"files\":[\"M a.rs\"]}\n---",
        )
        .expect("parsed");
        assert_eq!(parsed["branch"], serde_json::json!("main"));
    }

    #[tokio::test]
    async fn hybrid_unknown_tool_is_captured_in_the_slow_queue() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = session_policy("hybrid");
        let outcome = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    harness: "synthetic".into(),
                    session_id: "sess-unknown".into(),
                    digest:
                        "SESSION: sess-unknown\nEVENTS: -\n[tool:brand_new_tool] input={\"x\":1}"
                            .into(),
                    tool_events: vec!["brand_new_tool".into()],
                    completed: true,
                    ..Default::default()
                },
            )
            .await
            .expect("capture");
        assert!(!outcome.skipped, "hybrid never skips");
        assert!(!outcome.disabled);
        assert_eq!(outcome.priority, "queued");
        assert!(outcome.signals.is_empty());
        let calls = fake.calls();
        let creates = calls
            .iter()
            .filter(|sql| sql.contains("CREATE memory:"))
            .count();
        assert_eq!(
            creates, 1,
            "the unknown tool still produced a row: {calls:?}"
        );
        let vars = fake.smart_vars.lock().unwrap().clone();
        let mut details = String::new();
        for vars in &vars {
            for (key, value) in vars {
                if key.starts_with("det_") {
                    details.push_str(&crate::rows::scalar_string(value));
                    details.push(' ');
                }
            }
        }
        assert!(details.contains("queued"), "{details}");
        assert!(details.contains("brand_new_tool"), "{details}");
    }

    #[tokio::test]
    async fn signals_mode_gates_an_unknown_only_session() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = session_policy("signals");
        let outcome = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    session_id: "sess-gated".into(),
                    digest: "SESSION: sess-gated\nEVENTS: -".into(),
                    tool_events: vec!["brand_new_tool".into()],
                    completed: true,
                    ..Default::default()
                },
            )
            .await
            .expect("gated capture");
        assert!(outcome.skipped);
        assert!(outcome.disabled);
        assert_eq!(outcome.priority, "skip");
        assert!(
            fake.calls().is_empty(),
            "signals gate must not touch the DB"
        );
    }

    #[tokio::test]
    async fn hybrid_fast_path_marks_durable_work() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = session_policy("hybrid");
        let outcome = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    session_id: "sess-fast".into(),
                    digest: "SESSION: sess-fast\nEVENTS: file_edit, test_run".into(),
                    tool_events: vec!["file_edit".into(), "test_run".into()],
                    completed: true,
                    ..Default::default()
                },
            )
            .await
            .expect("capture");
        assert!(!outcome.skipped);
        assert_eq!(outcome.priority, "fast");
        assert!(outcome.signals.contains(&"file_edit".to_string()));
    }

    #[tokio::test]
    async fn repo_state_is_stored_and_derived_into_signals() {
        let fake = Arc::new(FakeDb::default());
        let mut service = SearchService::new(Some(fake.clone()), Some(fake_ai()));
        service.capture = session_policy("hybrid");
        let repo = serde_json::json!({
            "available": true,
            "coverage": "git",
            "branch": "main",
            "head": "abc1234",
            "base_head": "def5678",
            "dirty": true,
            "files": [" M Cargo.toml", "?? src/new.rs"],
            "paths": ["Cargo.toml", "src/new.rs"],
            "commits": ["abc1234 add dependency"],
            "diff_stat": " Cargo.toml | 1 +",
            "truncated": false,
            "note": ""
        });
        let digest = format!(
            "SESSION: sess-repo\nEVENTS: -\nTOOL_CALLS: 0\nREPO: {repo}\n---\n[user] fix it"
        );
        let outcome = service
            .capture_session_delta(
                &crate::ActorContext::LOCAL,
                &SessionCaptureParams {
                    project_name: "repo:⟨proj⟩".into(),
                    session_id: "sess-repo".into(),
                    digest,
                    completed: true,
                    ..Default::default()
                },
            )
            .await
            .expect("capture");
        assert_eq!(outcome.priority, "fast");
        assert!(outcome.signals.contains(&"commit".to_string()));
        assert!(outcome.signals.contains(&"dependency_change".to_string()));
        let vars = fake.smart_vars.lock().unwrap().clone();
        let mut details = String::new();
        for vars in &vars {
            for (key, value) in vars {
                if key.starts_with("det_") {
                    details.push_str(&crate::rows::scalar_string(value));
                    details.push(' ');
                }
            }
        }
        assert!(details.contains("main"), "{details}");
        assert!(details.contains("abc1234"), "{details}");
        assert!(details.contains("Cargo.toml"), "{details}");
        assert!(details.contains("commit"), "{details}");
    }
}
