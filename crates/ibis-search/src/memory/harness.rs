//! WQ-12 T0.3 — native harness transcript readers.
//!
//! Each supported harness writes a different transcript shape. The readers in
//! this module normalize all of them into the canonical [`SessionEvent`]
//! stream (`session` / `user` / `assistant` / `tool` / `end`) that
//! [`build_session_digest`](super::capture::build_session_digest) already
//! understands. The hook itself stays a single CLI line: the reader is Rust,
//! the fixture pins the shape, and an unknown/malformed transcript falls back
//! to a bounded raw tail instead of losing the capture (fail open).
//!
//! Supported shapes (verified against the harness docs, see
//! `evaluations/memory_capture/<harness>/README.md`):
//!
//! - **Cursor** — JSONL `{"role","message":{"content":[…]}}` (Claude-shaped
//!   content blocks, Cursor tool names, control records such as `turn_ended`
//!   ignored).
//! - **Copilot CLI** — JSONL dotted events (`session.start`, `user.message`,
//!   `assistant.message` with `toolRequests[]`, `tool.execution_complete`).
//! - **Claude Code** — JSONL `{"type":"user|assistant","message":{…},
//!   "sessionId","isSidechain"}` with `text`/`tool_use`/`tool_result` blocks.
//! - **OpenCode** — the `opencode export <id>` JSON document
//!   (`{info, messages:[{info, parts:[…]}]}`).
//!
//! The canonical synthetic shape from `evaluations/memory_capture/cases/` is
//! still accepted byte-for-byte.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;

use super::capture::{parse_transcript_jsonl, SessionEvent, MAX_TRANSCRIPT_LINES};

/// Raw-tail cap for the fail-open path. The digest builder applies its own
/// `max_delta_chars` cap and redaction afterwards.
pub const MAX_RAW_TAIL_CHARS: usize = 8_000;

/// Harness vocabulary. `Synthetic` is the canonical JSONL used by the eval
/// dataset and by callers that already normalized their transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    Cursor,
    Copilot,
    ClaudeCode,
    OpenCode,
    Synthetic,
    Unknown,
}

impl Harness {
    /// Stable harness id stored in `details.harness` / `provenance.tool`.
    pub fn as_str(self) -> &'static str {
        match self {
            Harness::Cursor => "cursor",
            Harness::Copilot => "copilot",
            Harness::ClaudeCode => "claude-code",
            Harness::OpenCode => "opencode",
            Harness::Synthetic => "synthetic",
            Harness::Unknown => "unknown",
        }
    }

    /// Parses a `--harness` value (case-insensitive, tolerant of the aliases
    /// used by the CLIs and by the plugin manifests).
    pub fn parse(raw: &str) -> Harness {
        match raw.trim().to_lowercase().replace('_', "-").as_str() {
            "cursor" => Harness::Cursor,
            "copilot" | "copilot-cli" | "github-copilot" => Harness::Copilot,
            "claude" | "claude-code" | "claudecode" => Harness::ClaudeCode,
            "opencode" | "open-code" => Harness::OpenCode,
            "synthetic" | "canonical" => Harness::Synthetic,
            _ => Harness::Unknown,
        }
    }
}

/// Result of one native read.
#[derive(Debug, Clone)]
pub struct HarnessTranscript {
    pub harness: Harness,
    pub events: Vec<SessionEvent>,
    /// `true` when the native parser could not read the transcript and the
    /// bounded raw tail was captured instead. The digest is still written.
    pub fallback: bool,
}

/// Reads one transcript, auto-detecting the harness when `requested` is
/// `Unknown`/empty. Canonical JSONL is accepted under any requested harness.
///
/// A native parse failure never returns `Err`: it produces a bounded raw-tail
/// digest (`fallback=true`) so a harness version change cannot silently drop a
/// session.
pub fn read_harness_transcript(
    raw: &str,
    requested: Harness,
    session_id: &str,
    project: Option<&str>,
) -> Result<HarnessTranscript, String> {
    if raw.trim().is_empty() {
        return Err("transcript is empty".to_string());
    }
    let detected = detect_harness(raw);
    let harness = match requested {
        Harness::Unknown => detected,
        other => other,
    };
    // WQ-12 T1.1: the CLI injects a canonical `{"type":"repo",…}` line (or an
    // `ibis_repo_state` key for the OpenCode export) into every transcript
    // shape. Native readers ignore it; this harness-independent pre-pass
    // attaches it to the event stream so the digest always sees the repo.
    let injected_repo = extract_injected_repo_state(raw);
    let events = match harness {
        Harness::Synthetic => parse_transcript_jsonl(raw)
            .map(|events| ensure_session_event(events, session_id, Harness::Synthetic, project)),
        Harness::Cursor => read_cursor(raw, session_id, project),
        Harness::Copilot => read_copilot(raw, session_id, project),
        Harness::ClaudeCode => read_claude_code(raw, session_id, project),
        Harness::OpenCode => read_opencode(raw, session_id, project),
        Harness::Unknown => Err("unrecognized transcript shape".to_string()),
    };
    match events {
        Ok(mut events) => {
            attach_injected_repo(&mut events, injected_repo);
            Ok(HarnessTranscript {
                harness,
                events,
                fallback: false,
            })
        }
        Err(err) => {
            tracing::warn!(
                harness = harness.as_str(),
                error = %err,
                "harness reader fell back to the bounded raw transcript tail"
            );
            let mut events = raw_tail_events(raw, session_id, harness, project);
            attach_injected_repo(&mut events, injected_repo);
            Ok(HarnessTranscript {
                harness,
                events,
                fallback: true,
            })
        }
    }
}

fn attach_injected_repo(events: &mut Vec<SessionEvent>, state: Option<Value>) {
    let Some(state) = state else {
        return;
    };
    if events
        .iter()
        .any(|event| matches!(event, SessionEvent::Repo { .. }))
    {
        return;
    }
    events.push(SessionEvent::Repo { state });
}

/// Finds the CLI-injected repo snapshot without re-implementing any harness
/// shape: an OpenCode export carries it as a top-level key, every JSONL shape
/// carries it as a canonical `{"type":"repo"}` record.
///
/// Public for the server-side capture path: `capture_session_delta` resolves
/// the project from the snapshot root when the hook could not pass a display
/// name (multi-project configs).
pub fn extract_injected_repo_state(raw: &str) -> Option<Value> {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
        if let Some(state) = map.get("ibis_repo_state").or_else(|| map.get("repo_state")) {
            return Some(state.clone());
        }
    }
    for line in raw.lines() {
        if !line.contains("\"repo\"") || !line.contains("\"type\"") {
            continue;
        }
        if let Ok(SessionEvent::Repo { state }) = serde_json::from_str::<SessionEvent>(line.trim())
        {
            return Some(state);
        }
    }
    None
}

/// Heuristic shape detection over the first lines of the transcript.
pub fn detect_harness(raw: &str) -> Harness {
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') && trimmed.contains("\"messages\"") && trimmed.contains("\"parts\"")
    {
        return Harness::OpenCode;
    }
    for line in raw.lines().take(8) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "session" => return Harness::Synthetic,
            "session.start" | "user.message" | "assistant.message" | "tool.execution_complete" => {
                return Harness::Copilot
            }
            "user" | "assistant"
                if value.get("parentUuid").is_some() || value.get("isSidechain").is_some() =>
            {
                return Harness::ClaudeCode
            }
            _ => {}
        }
        if value.get("parentUuid").is_some() || value.get("isSidechain").is_some() {
            return Harness::ClaudeCode;
        }
        if value.get("role").is_some() && value.get("message").is_some() {
            return Harness::Cursor;
        }
    }
    Harness::Unknown
}

// ─────────────────────────────────────────────────────────────────────────
// F4 — first-event timestamp (first-capture commit attribution)
// ─────────────────────────────────────────────────────────────────────────

/// Extracts the session start from the first timestamped event of a raw
/// transcript, using the harness-specific shape:
///
/// - **Cursor** — the `<timestamp>…</timestamp>` tag Cursor wraps around the
///   first user message (natural-language date with a `(UTC±h)` suffix), or a
///   per-event `timestamp`/`created_at` field in newer transcript versions.
/// - **Claude Code** — the top-level `timestamp` on the first event.
/// - **Copilot CLI** — the top-level `timestamp` on the first dotted event
///   (`session.start`).
/// - **OpenCode export** — `info.time.created` (epoch milliseconds, the
///   session start), else the first message's `info.time.created`.
/// - **Canonical/synthetic JSONL** — a `timestamp` (or `created_at`/`ts`)
///   field when the caller injects one.
///
/// The parser stops at the first timestamped event and never errors: a shape
/// without a timestamp returns `None`, and the CLI falls back to the transcript
/// file mtime. Work is bounded by [`MAX_TRANSCRIPT_LINES`] and by the caller's
/// 2 MiB transcript cap.
pub fn first_event_timestamp(raw: &str, requested: Harness) -> Option<SystemTime> {
    if raw.trim().is_empty() {
        return None;
    }
    let harness = match requested {
        Harness::Unknown => detect_harness(raw),
        other => other,
    };
    match harness {
        Harness::Cursor => first_jsonl_timestamp(raw, true),
        Harness::Copilot | Harness::ClaudeCode | Harness::Synthetic => {
            first_jsonl_timestamp(raw, false)
        }
        Harness::OpenCode => first_opencode_timestamp(raw),
        // Unknown shapes: try the JSONL envelope, then the OpenCode document.
        Harness::Unknown => {
            first_jsonl_timestamp(raw, true).or_else(|| first_opencode_timestamp(raw))
        }
    }
}

fn first_jsonl_timestamp(raw: &str, cursor_tags: bool) -> Option<SystemTime> {
    for (index, line) in raw.lines().enumerate() {
        if index >= MAX_TRANSCRIPT_LINES {
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(timestamp) = event_timestamp(&value) {
            return Some(timestamp);
        }
        if cursor_tags {
            if let Some(content) = value
                .get("message")
                .and_then(|message| message.get("content"))
            {
                if let Some(timestamp) = cursor_tag_timestamp(content) {
                    return Some(timestamp);
                }
            }
        }
    }
    None
}

fn event_timestamp(value: &Value) -> Option<SystemTime> {
    const FIELDS: [&str; 5] = ["timestamp", "created_at", "createdAt", "ts", "time"];
    for field in FIELDS {
        if let Some(timestamp) = value.get(field).and_then(parse_time_value) {
            return Some(timestamp);
        }
        if let Some(timestamp) = value
            .get("message")
            .and_then(|message| message.get(field))
            .and_then(parse_time_value)
        {
            return Some(timestamp);
        }
    }
    // OpenCode messages carry `time: {created, completed}`.
    value
        .get("time")
        .and_then(|time| time.get("created"))
        .and_then(parse_time_value)
}

fn first_opencode_timestamp(raw: &str) -> Option<SystemTime> {
    let value: Value = serde_json::from_str(raw).ok()?;
    // `info.time.created` is the session start, earlier than the first
    // message and therefore the correct first-capture lower bound.
    if let Some(timestamp) = value
        .pointer("/info/time/created")
        .and_then(parse_time_value)
    {
        return Some(timestamp);
    }
    let messages = value.get("messages").and_then(Value::as_array)?;
    for message in messages.iter().take(MAX_TRANSCRIPT_LINES) {
        if let Some(timestamp) = message
            .pointer("/info/time/created")
            .and_then(parse_time_value)
        {
            return Some(timestamp);
        }
    }
    None
}

/// A JSON timestamp value: RFC 3339/ISO-8601 text or epoch numbers. OpenCode
/// stores milliseconds; a 10-digit seconds value is accepted too.
fn parse_time_value(value: &Value) -> Option<SystemTime> {
    match value {
        Value::Number(number) => {
            let raw = number.as_f64()?;
            if !raw.is_finite() || raw <= 0.0 {
                return None;
            }
            let millis = if raw >= 100_000_000_000.0 {
                raw
            } else {
                raw * 1000.0
            };
            // Reject absurd epochs (beyond year ~5000) so a hostile value
            // cannot overflow `SystemTime` differently per platform.
            if millis > 100_000_000_000_000.0 {
                return None;
            }
            UNIX_EPOCH.checked_add(Duration::from_millis(millis as u64))
        }
        Value::String(text) => parse_timestamp_text(text),
        _ => None,
    }
}

/// `chrono` → `SystemTime` without panicking on an out-of-range timestamp:
/// a hostile transcript must not abort the capture (fail-open).
fn system_time_from_utc(dt: DateTime<Utc>) -> Option<SystemTime> {
    let seconds = dt.timestamp();
    // ~year 1000..=5138: far outside any real session, deterministic across
    // platforms (Windows FILETIME is narrower than `i64` seconds).
    if !(-100_000_000_000..=100_000_000_000).contains(&seconds) {
        return None;
    }
    let nanos = dt.timestamp_subsec_nanos();
    let base = if seconds >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))?
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))?
    };
    base.checked_add(Duration::from_nanos(u64::from(nanos)))
}

fn parse_timestamp_text(text: &str) -> Option<SystemTime> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return system_time_from_utc(parsed.with_timezone(&Utc));
    }
    // ISO-8601 variants with an explicit numeric offset.
    for format in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
    ] {
        if let Ok(parsed) = DateTime::parse_from_str(text, format) {
            return system_time_from_utc(parsed.with_timezone(&Utc));
        }
    }
    // No offset: harness timestamps are UTC; assume UTC rather than the
    // machine's local zone so the result is deterministic.
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return system_time_from_utc(Utc.from_utc_datetime(&parsed));
        }
    }
    None
}

/// Cursor wraps the first user message in
/// `<timestamp>Sunday, Nov 20, 2026, 10:00 AM (UTC+1)</timestamp>`.
fn cursor_tag_timestamp(content: &Value) -> Option<SystemTime> {
    let text = cursor_text(content);
    let start = text.find("<timestamp>")? + "<timestamp>".len();
    let end = text[start..].find("</timestamp>")? + start;
    parse_cursor_tag_timestamp(&text[start..end])
}

fn parse_cursor_tag_timestamp(raw: &str) -> Option<SystemTime> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(timestamp) = parse_timestamp_text(raw) {
        return Some(timestamp);
    }
    // The weekday is noise (and not always consistent) and the offset is a
    // `(UTC±h)` suffix, not an RFC 3339 offset.
    let (body, offset) = split_utc_suffix(raw);
    let body = body
        .split_once(',')
        .map(|(_, rest)| rest.trim())
        .unwrap_or(body);
    let offset = FixedOffset::east_opt(offset.unwrap_or(0))?;
    for format in [
        "%b %d, %Y, %I:%M %p",
        "%b %e, %Y, %I:%M %p",
        "%B %d, %Y, %I:%M %p",
        "%B %e, %Y, %I:%M %p",
        "%b %d, %Y, %H:%M",
        "%B %d, %Y, %H:%M",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(body, format) {
            let local = offset.from_local_datetime(&parsed).single()?;
            return system_time_from_utc(local.with_timezone(&Utc));
        }
    }
    None
}

fn split_utc_suffix(raw: &str) -> (&str, Option<i32>) {
    let trimmed = raw.trim_end();
    let Some(open) = trimmed.rfind('(') else {
        return (trimmed, None);
    };
    if !trimmed.ends_with(')') {
        return (trimmed, None);
    }
    let inner = trimmed[open + 1..trimmed.len() - 1].trim();
    let Some(rest) = inner
        .strip_prefix("UTC")
        .or_else(|| inner.strip_prefix("GMT"))
    else {
        return (trimmed, None);
    };
    (trimmed[..open].trim_end(), parse_utc_offset(rest.trim()))
}

fn parse_utc_offset(raw: &str) -> Option<i32> {
    if raw.is_empty() {
        return Some(0);
    }
    let sign = match raw.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits = raw[1..].trim();
    let (hours, minutes) = match digits.split_once(':') {
        Some((hours, minutes)) => (hours.parse::<i32>().ok()?, minutes.parse::<i32>().ok()?),
        None if digits.len() > 2 => {
            let split = digits.len() - 2;
            (
                digits[..split].parse::<i32>().ok()?,
                digits[split..].parse::<i32>().ok()?,
            )
        }
        None => (digits.parse::<i32>().ok()?, 0),
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

fn ensure_session_event(
    mut events: Vec<SessionEvent>,
    session_id: &str,
    harness: Harness,
    project: Option<&str>,
) -> Vec<SessionEvent> {
    if !events
        .iter()
        .any(|event| matches!(event, SessionEvent::Session { .. }))
        && !session_id.trim().is_empty()
    {
        events.insert(
            0,
            SessionEvent::Session {
                session_id: session_id.trim().to_string(),
                harness: harness.as_str().to_string(),
                project: project.map(str::to_string),
            },
        );
    }
    events
}

fn session_event(session_id: &str, harness: Harness, project: Option<&str>) -> SessionEvent {
    SessionEvent::Session {
        session_id: session_id.trim().to_string(),
        harness: harness.as_str().to_string(),
        project: project.map(str::to_string),
    }
}

fn raw_tail_events(
    raw: &str,
    session_id: &str,
    harness: Harness,
    project: Option<&str>,
) -> Vec<SessionEvent> {
    let tail: String = raw
        .chars()
        .rev()
        .take(MAX_RAW_TAIL_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    vec![
        session_event(session_id, harness, project),
        SessionEvent::User {
            text: format!("[raw transcript tail]\n{tail}"),
        },
        SessionEvent::End { completed: false },
    ]
}

// ─────────────────────────────────────────────────────────────────────────
// Cursor
// ─────────────────────────────────────────────────────────────────────────

fn read_cursor(
    raw: &str,
    session_id: &str,
    project: Option<&str>,
) -> Result<Vec<SessionEvent>, String> {
    let mut events = vec![session_event(session_id, Harness::Cursor, project)];
    let mut pending_tools: HashMap<String, usize> = HashMap::new();
    let mut saw_message = false;
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("cursor transcript line {}: {e}", index + 1))?;
        if index >= MAX_TRANSCRIPT_LINES {
            return Err(format!(
                "transcript has more than {MAX_TRANSCRIPT_LINES} events; refusing to parse"
            ));
        }
        // Control records (`turn_ended`, …) carry no conversational text.
        if value.get("role").is_none() {
            continue;
        }
        let role = value.get("role").and_then(Value::as_str).unwrap_or("");
        let content = value.get("message").and_then(|m| m.get("content"));
        let Some(content) = content else {
            continue;
        };
        saw_message = true;
        match role {
            "user" => {
                let text = cursor_text(content);
                if !text.is_empty() {
                    events.push(SessionEvent::User {
                        text: strip_cursor_context_tags(&text),
                    });
                }
                collect_tool_results(content, &mut events, &pending_tools);
            }
            "assistant" => {
                let text = cursor_text(content);
                if !text.is_empty() {
                    events.push(SessionEvent::Assistant { text });
                }
                collect_tool_calls(content, &mut events, &mut pending_tools);
            }
            "tool" => collect_tool_results(content, &mut events, &pending_tools),
            _ => {}
        }
    }
    if !saw_message {
        return Err("cursor transcript has no messages".to_string());
    }
    events.push(SessionEvent::End { completed: true });
    Ok(events)
}

fn cursor_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("text");
                if kind == "text" {
                    item.get("text").and_then(Value::as_str).map(str::to_string)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// Cursor wraps the first user message in `<timestamp>…</timestamp>` and
/// `<user_query>…</user_query>` tags. Strip the wrappers, keep the content.
fn strip_cursor_context_tags(text: &str) -> String {
    let mut text = text.trim().to_string();
    if text.starts_with("<timestamp>") {
        if let Some(end) = text.find("</timestamp>") {
            text = text[end + "</timestamp>".len()..].trim().to_string();
        }
    }
    if text.starts_with("<user_query>") {
        text = text["<user_query>".len()..].trim().to_string();
        if let Some(end) = text.rfind("</user_query>") {
            text.truncate(end);
            text = text.trim().to_string();
        }
    }
    text
}

fn collect_tool_calls(
    content: &Value,
    events: &mut Vec<SessionEvent>,
    pending: &mut HashMap<String, usize>,
) {
    let Value::Array(items) = content else {
        return;
    };
    for item in items {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "tool_use" && kind != "tool_call" {
            continue;
        }
        let name = item
            .get("name")
            .or_else(|| item.get("tool_name"))
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let input = item.get("input").or_else(|| item.get("arguments")).cloned();
        let id = item
            .get("id")
            .or_else(|| item.get("tool_use_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        events.push(SessionEvent::Tool {
            name,
            input,
            output: None,
        });
        if !id.is_empty() {
            pending.insert(id, events.len() - 1);
        }
    }
}

fn collect_tool_results(
    content: &Value,
    events: &mut [SessionEvent],
    pending: &HashMap<String, usize>,
) {
    let Value::Array(items) = content else {
        return;
    };
    for item in items {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "tool_result" {
            continue;
        }
        let id = item
            .get("tool_use_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(index) = pending.get(id) else {
            continue;
        };
        if let Some(SessionEvent::Tool { output, .. }) = events.get_mut(*index) {
            *output = item.get("content").cloned();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Copilot CLI
// ─────────────────────────────────────────────────────────────────────────

fn read_copilot(
    raw: &str,
    session_id: &str,
    project: Option<&str>,
) -> Result<Vec<SessionEvent>, String> {
    let mut resolved_session = session_id.trim().to_string();
    let mut events = Vec::new();
    let mut pending_tools: HashMap<String, usize> = HashMap::new();
    let mut saw_message = false;
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if index >= MAX_TRANSCRIPT_LINES {
            return Err(format!(
                "transcript has more than {MAX_TRANSCRIPT_LINES} events; refusing to parse"
            ));
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("copilot transcript line {}: {e}", index + 1))?;
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let data = value.get("data").unwrap_or(&Value::Null);
        match kind {
            "session.start" => {
                if resolved_session.is_empty() {
                    resolved_session = data
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                }
            }
            "user.message" => {
                saw_message = true;
                if let Some(text) = data.get("content").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        events.push(SessionEvent::User {
                            text: text.to_string(),
                        });
                    }
                }
            }
            "assistant.message" => {
                saw_message = true;
                if let Some(text) = data.get("content").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        events.push(SessionEvent::Assistant {
                            text: text.to_string(),
                        });
                    }
                }
                if let Some(requests) = data.get("toolRequests").and_then(Value::as_array) {
                    for request in requests {
                        let name = request
                            .get("name")
                            .or_else(|| request.get("toolName"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let input = request
                            .get("arguments")
                            .or_else(|| request.get("args"))
                            .map(parse_maybe_json)
                            .or_else(|| request.get("input").cloned());
                        let id = request
                            .get("toolCallId")
                            .or_else(|| request.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        events.push(SessionEvent::Tool {
                            name,
                            input,
                            output: None,
                        });
                        if !id.is_empty() {
                            pending_tools.insert(id, events.len() - 1);
                        }
                    }
                }
            }
            "tool.execution_start" => {
                let id = data
                    .get("toolCallId")
                    .or_else(|| data.get("toolCallID"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = data
                    .get("toolName")
                    .or_else(|| data.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let input = data
                    .get("arguments")
                    .or_else(|| data.get("args"))
                    .map(parse_maybe_json)
                    .or_else(|| data.get("input").cloned());
                events.push(SessionEvent::Tool {
                    name,
                    input,
                    output: None,
                });
                if !id.is_empty() {
                    pending_tools.insert(id, events.len() - 1);
                }
            }
            "tool.execution_complete" => {
                let id = data
                    .get("toolCallId")
                    .or_else(|| data.get("toolCallID"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let output = copilot_tool_output(data);
                if let Some(index) = pending_tools.get(id) {
                    if let Some(SessionEvent::Tool { output: slot, .. }) = events.get_mut(*index) {
                        *slot = output;
                    }
                } else {
                    // A complete event without a matching request: keep the
                    // tool evidence instead of dropping it.
                    let name = data
                        .get("toolName")
                        .or_else(|| data.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    events.push(SessionEvent::Tool {
                        name,
                        input: None,
                        output,
                    });
                }
            }
            _ => {}
        }
    }
    if !saw_message {
        return Err("copilot transcript has no messages".to_string());
    }
    let mut out = vec![session_event(&resolved_session, Harness::Copilot, project)];
    out.append(&mut events);
    out.push(SessionEvent::End { completed: true });
    Ok(out)
}

fn copilot_tool_output(data: &Value) -> Option<Value> {
    let mut output = serde_json::Map::new();
    let paths = data
        .get("toolTelemetry")
        .and_then(|telemetry| telemetry.get("properties"))
        .and_then(|properties| properties.get("filePaths"))
        .and_then(Value::as_str);
    if let Some(paths) = paths {
        if let Ok(Value::Array(files)) = serde_json::from_str::<Value>(paths) {
            output.insert("files".to_string(), Value::Array(files));
        }
    }
    if let Some(result) = data.get("result").or_else(|| data.get("output")) {
        output.insert("result".to_string(), result.clone());
    }
    if output.is_empty() {
        None
    } else {
        Some(Value::Object(output))
    }
}

fn parse_maybe_json(value: &Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| value.clone()),
        other => other.clone(),
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Claude Code
// ─────────────────────────────────────────────────────────────────────────

fn read_claude_code(
    raw: &str,
    session_id: &str,
    project: Option<&str>,
) -> Result<Vec<SessionEvent>, String> {
    let mut resolved_session = session_id.trim().to_string();
    let mut events = Vec::new();
    let mut pending_tools: HashMap<String, usize> = HashMap::new();
    let mut saw_message = false;
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if index >= MAX_TRANSCRIPT_LINES {
            return Err(format!(
                "transcript has more than {MAX_TRANSCRIPT_LINES} events; refusing to parse"
            ));
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("claude-code transcript line {}: {e}", index + 1))?;
        if resolved_session.is_empty() {
            if let Some(id) = value.get("sessionId").and_then(Value::as_str) {
                resolved_session = id.to_string();
            }
        }
        // Subagent sidechains are separate conversations; the main transcript
        // carries the durable outcome and the sidechain would duplicate it.
        if value
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let content = value.get("message").and_then(|m| m.get("content"));
        let Some(content) = content else {
            continue;
        };
        match kind {
            "user" => {
                saw_message = true;
                let text = cursor_text(content);
                if !text.is_empty() {
                    events.push(SessionEvent::User { text });
                }
                collect_tool_results(content, &mut events, &pending_tools);
            }
            "assistant" => {
                saw_message = true;
                let text = cursor_text(content);
                if !text.is_empty() {
                    events.push(SessionEvent::Assistant { text });
                }
                collect_tool_calls(content, &mut events, &mut pending_tools);
            }
            _ => {}
        }
    }
    if !saw_message {
        return Err("claude-code transcript has no messages".to_string());
    }
    let mut out = vec![session_event(
        &resolved_session,
        Harness::ClaudeCode,
        project,
    )];
    out.append(&mut events);
    out.push(SessionEvent::End { completed: true });
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────
// OpenCode (`opencode export <sessionID>`)
// ─────────────────────────────────────────────────────────────────────────

fn read_opencode(
    raw: &str,
    session_id: &str,
    project: Option<&str>,
) -> Result<Vec<SessionEvent>, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|e| format!("opencode export is not valid JSON: {e}"))?;
    let mut resolved_session = session_id.trim().to_string();
    if resolved_session.is_empty() {
        if let Some(id) = value
            .get("info")
            .and_then(|info| info.get("id"))
            .and_then(Value::as_str)
        {
            resolved_session = id.to_string();
        }
    }
    let messages = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "opencode export has no messages array".to_string())?;
    if messages.len() > MAX_TRANSCRIPT_LINES {
        return Err(format!(
            "transcript has more than {MAX_TRANSCRIPT_LINES} events; refusing to parse"
        ));
    }
    let mut events = vec![session_event(&resolved_session, Harness::OpenCode, project)];
    let mut saw_message = false;
    let mut completed = true;
    for message in messages {
        let info = message.get("info").unwrap_or(&Value::Null);
        let role = info
            .get("role")
            .or_else(|| message.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let parts = message
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match role {
            "user" => {
                saw_message = true;
                let text = opencode_text(&parts);
                if !text.is_empty() {
                    events.push(SessionEvent::User { text });
                }
            }
            "assistant" => {
                saw_message = true;
                if info.get("error").is_some()
                    || info.get("finish").and_then(Value::as_str) == Some("error")
                {
                    completed = false;
                }
                let text = opencode_text(&parts);
                if !text.is_empty() {
                    events.push(SessionEvent::Assistant { text });
                }
                for part in &parts {
                    if part.get("type").and_then(Value::as_str) != Some("tool") {
                        continue;
                    }
                    let name = part
                        .get("tool")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let state = part.get("state").unwrap_or(&Value::Null);
                    let input = state.get("input").or_else(|| part.get("input")).cloned();
                    let output = state.get("output").or_else(|| part.get("output")).cloned();
                    events.push(SessionEvent::Tool {
                        name,
                        input,
                        output,
                    });
                }
            }
            _ => {}
        }
    }
    if !saw_message {
        return Err("opencode export has no user/assistant messages".to_string());
    }
    events.push(SessionEvent::End { completed });
    Ok(events)
}

fn opencode_text(parts: &[Value]) -> String {
    parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(path: &str) -> String {
        let root = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../evaluations/memory_capture"
        );
        std::fs::read_to_string(format!("{root}/{path}"))
            .unwrap_or_else(|e| panic!("read fixture {path}: {e}"))
    }

    fn texts(events: &[SessionEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::User { text } | SessionEvent::Assistant { text } => {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn tool_names(events: &[SessionEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Tool { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn detects_every_supported_shape() {
        assert_eq!(
            detect_harness(&fixture("cursor/stop.jsonl")),
            Harness::Cursor
        );
        assert_eq!(
            detect_harness(&fixture("copilot/events.jsonl")),
            Harness::Copilot
        );
        assert_eq!(
            detect_harness(&fixture("claude-code/transcript.jsonl")),
            Harness::ClaudeCode
        );
        assert_eq!(
            detect_harness(&fixture("opencode/session.json")),
            Harness::OpenCode
        );
        assert_eq!(
            detect_harness(&fixture("cases/c01_rule_explicit.jsonl")),
            Harness::Synthetic
        );
        assert_eq!(detect_harness("not a transcript"), Harness::Unknown);
    }

    #[test]
    fn reads_cursor_transcript_and_strips_context_tags() {
        let outcome = read_harness_transcript(
            &fixture("cursor/stop.jsonl"),
            Harness::Cursor,
            "conv-cursor",
            Some("ibis"),
        )
        .expect("read cursor");
        assert!(!outcome.fallback);
        assert_eq!(outcome.harness, Harness::Cursor);
        let texts = texts(&outcome.events);
        assert!(texts[0].contains("never retry"), "{texts:?}");
        assert!(!texts[0].contains("<user_query>"), "{texts:?}");
        assert!(!texts[0].contains("<timestamp>"), "{texts:?}");
        assert!(texts
            .iter()
            .any(|text| text.contains("widening the predicate")));
        assert_eq!(tool_names(&outcome.events), vec!["StrReplace", "Shell"]);
        match &outcome.events[0] {
            SessionEvent::Session {
                session_id,
                harness,
                ..
            } => {
                assert_eq!(session_id, "conv-cursor");
                assert_eq!(harness, "cursor");
            }
            other => panic!("first event is not a session: {other:?}"),
        }
    }

    #[test]
    fn reads_copilot_transcript_with_tool_files() {
        let outcome = read_harness_transcript(
            &fixture("copilot/events.jsonl"),
            Harness::Copilot,
            "",
            Some("ibis"),
        )
        .expect("read copilot");
        assert!(!outcome.fallback);
        let texts = texts(&outcome.events);
        assert!(
            texts[0].contains("consolidation retry test is flaky"),
            "{texts:?}"
        );
        assert!(texts
            .iter()
            .any(|text| text.contains("widening the predicate")));
        assert_eq!(
            tool_names(&outcome.events),
            vec!["str_replace_editor", "bash"]
        );
        let files = outcome
            .events
            .iter()
            .find_map(|event| match event {
                SessionEvent::Tool {
                    output: Some(output),
                    ..
                } => output.get("files").and_then(Value::as_array),
                _ => None,
            })
            .expect("tool output files");
        assert!(files
            .iter()
            .any(|file| file == "crates/ibis-db/src/exec.rs"));
        match &outcome.events[0] {
            SessionEvent::Session { session_id, .. } => {
                assert_eq!(session_id, "copilot-session-1")
            }
            other => panic!("first event is not a session: {other:?}"),
        }
    }

    #[test]
    fn reads_claude_code_transcript_and_skips_sidechains() {
        let outcome = read_harness_transcript(
            &fixture("claude-code/transcript.jsonl"),
            Harness::ClaudeCode,
            "",
            Some("ibis"),
        )
        .expect("read claude-code");
        assert!(!outcome.fallback);
        let texts = texts(&outcome.events);
        assert!(
            !texts.iter().any(|text| text.contains("sidechain noise")),
            "{texts:?}"
        );
        assert!(texts
            .iter()
            .any(|text| text.contains("widening the predicate")));
        assert_eq!(tool_names(&outcome.events), vec!["Edit", "Bash"]);
        let edit = outcome
            .events
            .iter()
            .find_map(|event| match event {
                SessionEvent::Tool { name, output, .. } if name == "Edit" => Some(output),
                _ => None,
            })
            .expect("Edit tool");
        assert!(edit.is_some(), "tool_result must attach to the tool call");
    }

    #[test]
    fn reads_opencode_export() {
        let outcome = read_harness_transcript(
            &fixture("opencode/session.json"),
            Harness::OpenCode,
            "",
            Some("ibis"),
        )
        .expect("read opencode");
        assert!(!outcome.fallback);
        let texts = texts(&outcome.events);
        assert!(texts[0].contains("local-only"), "{texts:?}");
        assert!(texts.iter().any(|text| text.contains("local_only:M")));
        assert_eq!(tool_names(&outcome.events), vec!["bash"]);
        let output = outcome
            .events
            .iter()
            .find_map(|event| match event {
                SessionEvent::Tool { output, .. } => output.clone(),
                _ => None,
            })
            .expect("tool output");
        assert!(output.as_str().unwrap_or("").contains("12 passed"));
        match &outcome.events[0] {
            SessionEvent::Session { session_id, .. } => {
                assert_eq!(session_id, "ses_opencode_1")
            }
            other => panic!("first event is not a session: {other:?}"),
        }
    }

    #[test]
    fn opencode_error_marks_the_turn_incomplete() {
        let raw = r#"{"info":{"id":"ses_err"},"messages":[
            {"info":{"role":"user"},"parts":[{"type":"text","text":"hi"}]},
            {"info":{"role":"assistant","finish":"error"},"parts":[]}
        ]}"#;
        let outcome = read_harness_transcript(raw, Harness::OpenCode, "", None).expect("read");
        assert!(matches!(
            outcome.events.last(),
            Some(SessionEvent::End { completed: false })
        ));
    }

    #[test]
    fn malformed_native_transcript_falls_back_to_the_raw_tail() {
        let raw = "{\"role\":\"user\"}\n{broken";
        let outcome =
            read_harness_transcript(raw, Harness::Cursor, "s1", None).expect("fallback read");
        assert!(outcome.fallback);
        assert!(matches!(
            outcome.events.first(),
            Some(SessionEvent::Session { .. })
        ));
        assert!(texts(&outcome.events)[0].contains("[raw transcript tail]"));
        assert!(matches!(
            outcome.events.last(),
            Some(SessionEvent::End { completed: false })
        ));
    }

    #[test]
    fn unknown_shape_falls_back_and_still_has_a_session() {
        let outcome = read_harness_transcript("plain text, no JSON", Harness::Unknown, "s1", None)
            .expect("fallback read");
        assert!(outcome.fallback);
        assert_eq!(outcome.harness, Harness::Unknown);
        assert!(matches!(
            outcome.events.first(),
            Some(SessionEvent::Session { .. })
        ));
    }

    #[test]
    fn canonical_transcript_is_unchanged() {
        let raw = fixture("cases/c01_rule_explicit.jsonl");
        let outcome =
            read_harness_transcript(&raw, Harness::Synthetic, "", None).expect("canonical");
        assert!(!outcome.fallback);
        assert_eq!(outcome.events.len(), 5);
        assert!(matches!(outcome.events[0], SessionEvent::Session { .. }));
    }

    #[test]
    fn injected_repo_state_rides_every_harness_shape() {
        let repo_line = r#"{"type":"repo","state":{"available":true,"branch":"main","files":["M src/a.rs"],"paths":["src/a.rs"]}}"#;
        let cursor = format!("{}\n{repo_line}\n", fixture("cursor/stop.jsonl").trim_end());
        let outcome = read_harness_transcript(&cursor, Harness::Cursor, "c", None).expect("cursor");
        assert!(
            matches!(outcome.events.last(), Some(SessionEvent::Repo { .. })),
            "the repo record must ride the Cursor reader: {:?}",
            outcome.events.last()
        );

        let opencode = r#"{"info":{"id":"ses_repo"},"messages":[{"info":{"role":"user"},"parts":[{"type":"text","text":"hi"}]}],"ibis_repo_state":{"available":false,"coverage":"transcript_only"}}"#;
        let outcome =
            read_harness_transcript(opencode, Harness::OpenCode, "", None).expect("opencode");
        match outcome.events.last() {
            Some(SessionEvent::Repo { state }) => {
                assert_eq!(state["available"], serde_json::json!(false));
            }
            other => panic!("missing OpenCode repo state: {other:?}"),
        }
    }

    #[test]
    fn injected_repo_state_survives_the_raw_tail_fallback() {
        let raw = "{\"role\":\"user\"}\n{broken\n{\"type\":\"repo\",\"state\":{\"available\":true,\"branch\":\"main\"}}";
        let outcome = read_harness_transcript(raw, Harness::Cursor, "s1", None).expect("fallback");
        assert!(outcome.fallback);
        assert!(
            matches!(outcome.events.last(), Some(SessionEvent::Repo { .. })),
            "{:?}",
            outcome.events
        );
    }

    #[test]
    fn harness_aliases_parse() {
        assert_eq!(Harness::parse("Cursor"), Harness::Cursor);
        assert_eq!(Harness::parse("claude_code"), Harness::ClaudeCode);
        assert_eq!(Harness::parse("copilot-cli"), Harness::Copilot);
        assert_eq!(Harness::parse("opencode"), Harness::OpenCode);
        assert_eq!(Harness::parse("bogus"), Harness::Unknown);
    }

    // ---------- F4: first-event timestamp ----------

    fn at(rfc3339: &str) -> SystemTime {
        SystemTime::from(
            DateTime::parse_from_rfc3339(rfc3339)
                .unwrap_or_else(|e| panic!("timestamp {rfc3339}: {e}"))
                .with_timezone(&Utc),
        )
    }

    #[test]
    fn first_event_timestamp_reads_every_harness_shape() {
        // Cursor: the `<timestamp>` tag on the first user message (the
        // fixture's `(UTC+1)` offset means 10:00 local is 09:00Z).
        assert_eq!(
            first_event_timestamp(&fixture("cursor/stop.jsonl"), Harness::Cursor),
            Some(at("2026-11-20T09:00:00Z"))
        );
        // Cursor: the per-event `timestamp` variant.
        assert_eq!(
            first_event_timestamp(&fixture("cursor/stop_timestamped.jsonl"), Harness::Cursor),
            Some(at("2026-11-20T10:00:00Z"))
        );
        // Copilot: `session.start` carries the first timestamp.
        assert_eq!(
            first_event_timestamp(&fixture("copilot/events.jsonl"), Harness::Copilot),
            Some(at("2026-11-20T10:00:00Z"))
        );
        // Claude Code: the first event timestamp.
        assert_eq!(
            first_event_timestamp(
                &fixture("claude-code/transcript.jsonl"),
                Harness::ClaudeCode
            ),
            Some(at("2026-11-20T10:00:00Z"))
        );
        // OpenCode: the session `info.time.created` (epoch ms), earlier than
        // the first message.
        assert_eq!(
            first_event_timestamp(&fixture("opencode/session_timed.json"), Harness::OpenCode),
            Some(at("2026-11-20T09:59:00Z"))
        );
        // Canonical: an injected timestamp on the session record.
        let canonical = r#"{"type":"session","session_id":"s","harness":"synthetic","timestamp":"2026-11-20T10:00:00Z"}
{"type":"end","completed":true}"#;
        assert_eq!(
            first_event_timestamp(canonical, Harness::Synthetic),
            Some(at("2026-11-20T10:00:00Z"))
        );
        // Auto-detection uses the same parser.
        assert_eq!(
            first_event_timestamp(&fixture("copilot/events.jsonl"), Harness::Unknown),
            Some(at("2026-11-20T10:00:00Z"))
        );
    }

    #[test]
    fn first_event_timestamp_is_first_not_last() {
        let raw = r#"{"type":"session","session_id":"s","harness":"synthetic"}
{"type":"user","text":"hi","timestamp":"2026-11-20T10:00:00Z"}
{"type":"assistant","text":"later","timestamp":"2026-11-20T10:00:05Z"}"#;
        assert_eq!(
            first_event_timestamp(raw, Harness::Synthetic),
            Some(at("2026-11-20T10:00:00Z"))
        );

        // A leading untimestamped record is skipped; the first timestamped
        // one still wins over a later event.
        let raw = r#"{"type":"session","session_id":"s"}
{"type":"user","text":"hi","created_at":"2026-11-20T10:00:00Z"}
{"type":"user","text":"later","created_at":"2026-11-20T11:00:00Z"}"#;
        assert_eq!(
            first_event_timestamp(raw, Harness::Synthetic),
            Some(at("2026-11-20T10:00:00Z"))
        );
    }

    #[test]
    fn first_event_timestamp_returns_none_without_timestamps() {
        // The base OpenCode fixture predates the `time` fields.
        assert_eq!(
            first_event_timestamp(&fixture("opencode/session.json"), Harness::OpenCode),
            None
        );
        assert_eq!(
            first_event_timestamp(
                &fixture("cases/c01_rule_explicit.jsonl"),
                Harness::Synthetic
            ),
            None
        );
        assert_eq!(
            first_event_timestamp("plain text, no JSON", Harness::Unknown),
            None
        );
        assert_eq!(first_event_timestamp("", Harness::Cursor), None);
        assert_eq!(
            first_event_timestamp(r#"{"timestamp":"not-a-date"}"#, Harness::Cursor),
            None
        );
        assert_eq!(
            first_event_timestamp(r#"{"timestamp":"2026-13-45T99:99:99Z"}"#, Harness::Cursor),
            None
        );
    }

    #[test]
    fn cursor_tag_timestamp_parses_the_utc_offset() {
        let zero = json!({
            "role": "user",
            "message": {"content": [{"type": "text", "text": "<timestamp>Fri, Nov 20, 2026, 10:00 AM (UTC)</timestamp>"}]}
        });
        assert_eq!(
            first_event_timestamp(&zero.to_string(), Harness::Cursor),
            Some(at("2026-11-20T10:00:00Z"))
        );

        let west = json!({
            "role": "user",
            "message": {"content": [{"type": "text", "text": "<timestamp>Friday, Nov 20, 2026, 10:00 AM (UTC-05:00)</timestamp>"}]}
        });
        assert_eq!(
            first_event_timestamp(&west.to_string(), Harness::Cursor),
            Some(at("2026-11-20T15:00:00Z"))
        );
    }

    #[test]
    fn opencode_timestamp_falls_back_to_the_first_message() {
        let raw = r#"{"info":{"id":"ses_x"},"messages":[
{"info":{"role":"user","time":{"created":1795168800000}},"parts":[{"type":"text","text":"hi"}]},
{"info":{"role":"assistant","time":{"created":1795168860000}},"parts":[]}]}"#;
        assert_eq!(
            first_event_timestamp(raw, Harness::OpenCode),
            Some(at("2026-11-20T10:00:00Z"))
        );
    }

    #[test]
    fn epoch_seconds_are_accepted() {
        assert_eq!(
            first_event_timestamp(r#"{"timestamp":1795168800}"#, Harness::Cursor),
            Some(at("2026-11-20T10:00:00Z"))
        );
    }

    #[test]
    fn hostile_timestamps_do_not_panic() {
        // Out-of-range values must return None, never abort the capture.
        assert_eq!(
            first_event_timestamp(r#"{"timestamp":1e30}"#, Harness::Cursor),
            None
        );
        assert_eq!(
            first_event_timestamp(r#"{"timestamp":"262143-12-31T23:59:59Z"}"#, Harness::Cursor),
            None
        );
        assert_eq!(
            first_event_timestamp(
                r#"{"timestamp":"-262144-01-01T00:00:00Z"}"#,
                Harness::Cursor
            ),
            None
        );
    }
}
