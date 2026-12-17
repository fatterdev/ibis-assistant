//! WQ-14 T0.1 - product health contract and closed metric vocabulary.
//!
//! This module is the additive, content-free contract shared by the collector,
//! the advice engine, the MCP surfaces and the CLI. It performs no I/O and
//! changes no existing behavior. The config block lives in [`crate::config`]
//! (`health.*`); this module only defines the types and the closed vocabulary.
//!
//! Design rules (WQ-14 D4/D6/D7):
//! - metric names are a closed enum: an unknown name is rejected by serde;
//! - units and scopes are derived from the name, never supplied by the caller;
//! - labels use a closed key set, so a probe cannot invent a free-form label;
//! - the snapshot is a set of sections, each a list of [`MetricSample`]s, so
//!   the payload cannot carry query text, memory content or file paths by
//!   construction. Human-readable `warnings` are the only free strings and
//!   must stay content-free (enforced by the T3.1 audit).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// Version of the serialized [`HealthSnapshot`] contract.
pub const HEALTH_SCHEMA_VERSION: u32 = 1;

/// Severity shared by advice and notifications.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warn,
    Error,
}

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warn => "warn",
            Severity::Error => "error",
        }
    }

    /// Case-insensitive parse; unknown values return `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "info" => Some(Severity::Info),
            "warn" => Some(Severity::Warn),
            "error" => Some(Severity::Error),
            _ => None,
        }
    }

    /// `info` < `warn` < `error`; useful for "worst severity" reductions.
    pub const fn rank(self) -> u8 {
        match self {
            Severity::Info => 0,
            Severity::Warn => 1,
            Severity::Error => 2,
        }
    }
}

/// Advice execution mode (D3: `auto_safe` is the shipped default).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum HealthAdviceMode {
    Off,
    Advise,
    AutoSafe,
}

impl HealthAdviceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            HealthAdviceMode::Off => "off",
            HealthAdviceMode::Advise => "advise",
            HealthAdviceMode::AutoSafe => "auto_safe",
        }
    }

    /// Case-insensitive parse; unknown values return `None`. Callers must
    /// degrade to `advise`, never silently enable automatic actions.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(HealthAdviceMode::Off),
            "advise" => Some(HealthAdviceMode::Advise),
            "auto_safe" => Some(HealthAdviceMode::AutoSafe),
            _ => None,
        }
    }
}

/// Snapshot status. `disabled` is used when `health.enabled=false` and the
/// surface still has a last snapshot to show.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    Ok,
    Degraded,
    Error,
    Disabled,
}

impl HealthStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            HealthStatus::Ok => "ok",
            HealthStatus::Degraded => "degraded",
            HealthStatus::Error => "error",
            HealthStatus::Disabled => "disabled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ok" => Some(HealthStatus::Ok),
            "degraded" => Some(HealthStatus::Degraded),
            "error" => Some(HealthStatus::Error),
            "disabled" => Some(HealthStatus::Disabled),
            _ => None,
        }
    }
}

/// Scope of a snapshot or a metric.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum HealthScope {
    Global,
    Project,
}

impl HealthScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            HealthScope::Global => "global",
            HealthScope::Project => "project",
        }
    }

    /// Case-insensitive parse; unknown values return `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "global" => Some(HealthScope::Global),
            "project" => Some(HealthScope::Project),
            _ => None,
        }
    }
}

/// Closed snapshot section keys (WQ-14 spec section 6.1).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum HealthSection {
    Memory,
    Usage,
    Efficacy,
    Storage,
    Git,
    Ai,
    Runtime,
}

impl HealthSection {
    /// Case-insensitive parse; unknown values return `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "memory" => Some(HealthSection::Memory),
            "usage" => Some(HealthSection::Usage),
            "efficacy" => Some(HealthSection::Efficacy),
            "storage" => Some(HealthSection::Storage),
            "git" => Some(HealthSection::Git),
            "ai" => Some(HealthSection::Ai),
            "runtime" => Some(HealthSection::Runtime),
            _ => None,
        }
    }

    pub const ALL: &'static [HealthSection] = &[
        HealthSection::Memory,
        HealthSection::Usage,
        HealthSection::Efficacy,
        HealthSection::Storage,
        HealthSection::Git,
        HealthSection::Ai,
        HealthSection::Runtime,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            HealthSection::Memory => "memory",
            HealthSection::Usage => "usage",
            HealthSection::Efficacy => "efficacy",
            HealthSection::Storage => "storage",
            HealthSection::Git => "git",
            HealthSection::Ai => "ai",
            HealthSection::Runtime => "runtime",
        }
    }
}

/// Closed unit vocabulary. `days`/`hours` extend the spec's illustrative list
/// for the two age metrics (`memory.pending_review.oldest_days`,
/// `git.ingest_lag_hours`, `efficacy.recall_age_median_days`).
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum MetricUnit {
    #[default]
    Count,
    Bytes,
    Ms,
    Ratio,
    Usd,
    Seconds,
    Days,
    Hours,
}

impl MetricUnit {
    pub const fn as_str(self) -> &'static str {
        match self {
            MetricUnit::Count => "count",
            MetricUnit::Bytes => "bytes",
            MetricUnit::Ms => "ms",
            MetricUnit::Ratio => "ratio",
            MetricUnit::Usd => "usd",
            MetricUnit::Seconds => "seconds",
            MetricUnit::Days => "days",
            MetricUnit::Hours => "hours",
        }
    }
}

/// Closed label keys. Values stay strings (tool names, table names, provider
/// names, rule ids) but the key cannot be invented by a probe.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MetricLabelKey {
    Table,
    Tool,
    Kind,
    Status,
    Provider,
    Model,
    Name,
    Actor,
    Project,
    Rule,
    Source,
    Section,
    Op,
    Version,
}

impl MetricLabelKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            MetricLabelKey::Table => "table",
            MetricLabelKey::Tool => "tool",
            MetricLabelKey::Kind => "kind",
            MetricLabelKey::Status => "status",
            MetricLabelKey::Provider => "provider",
            MetricLabelKey::Model => "model",
            MetricLabelKey::Name => "name",
            MetricLabelKey::Actor => "actor",
            MetricLabelKey::Project => "project",
            MetricLabelKey::Rule => "rule",
            MetricLabelKey::Source => "source",
            MetricLabelKey::Section => "section",
            MetricLabelKey::Op => "op",
            MetricLabelKey::Version => "version",
        }
    }

    /// Parses one of the closed label keys. Unknown keys are dropped by the
    /// metric reader so a legacy/corrupt row cannot inject a free-form label.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "table" => MetricLabelKey::Table,
            "tool" => MetricLabelKey::Tool,
            "kind" => MetricLabelKey::Kind,
            "status" => MetricLabelKey::Status,
            "provider" => MetricLabelKey::Provider,
            "model" => MetricLabelKey::Model,
            "name" => MetricLabelKey::Name,
            "actor" => MetricLabelKey::Actor,
            "project" => MetricLabelKey::Project,
            "rule" => MetricLabelKey::Rule,
            "source" => MetricLabelKey::Source,
            "section" => MetricLabelKey::Section,
            "op" => MetricLabelKey::Op,
            "version" => MetricLabelKey::Version,
            _ => return None,
        })
    }
}

/// The closed `memory_kind` vocabulary (the DB enum in `schema.rs`). Used to
/// keep the `kind` metric label a known name even if a legacy/corrupt row or a
/// future writer bypasses the DB type.
pub const MEMORY_KINDS: &[&str] = &[
    "decision",
    "fix",
    "constraint",
    "rule",
    "gotcha",
    "design",
    "fact",
    "working_state",
    "observation",
    "reasoning",
];

/// Maximum length of a metric label value.
pub const MAX_LABEL_VALUE_CHARS: usize = 64;
/// Maximum length of a human-readable snapshot warning.
pub const MAX_WARNING_CHARS: usize = 200;
/// Maximum length of an advice message.
pub const MAX_ADVICE_MESSAGE_CHARS: usize = 200;

/// A project key is a bounded slug: letters, digits, `.`, `_`, `-`.
pub fn is_safe_project_key(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.chars().count() <= MAX_LABEL_VALUE_CHARS
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn is_token_char(ch: char, extra: &[char]) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') || extra.contains(&ch)
}

fn is_safe_token(value: &str, extra: &[char], max_chars: usize) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.chars().count() <= max_chars
        && value.chars().all(|ch| is_token_char(ch, extra))
}

/// Stricter token for enum-like label values (tool/table/name/status/...):
/// no dots, so a file name cannot masquerade as a known name.
fn is_safe_name_token(value: &str, extra: &[char], max_chars: usize) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.chars().count() <= max_chars
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') || extra.contains(&ch))
}

fn is_safe_timestamp(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.chars().count() <= 40
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | ':' | '.' | '+' | 'Z'))
}

/// Truncates a string at the first SQL statement keyword and replaces the
/// remainder with `[sql]`. Health SQL is static, but a driver error can echo
/// the statement (and therefore a bound value); logs and warnings must not
/// carry it.
fn redact_sql(input: &str) -> String {
    let upper = input.to_ascii_uppercase();
    for marker in [
        "SELECT ",
        "CREATE ",
        "UPDATE ",
        "UPSERT ",
        "DELETE ",
        "INSERT ",
        "BEGIN TRANSACTION",
        "COMMIT TRANSACTION",
    ] {
        if let Some(position) = upper.find(marker) {
            let mut out = input[..position].trim_end().to_string();
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("[sql]");
            return out;
        }
    }
    for marker in ["QUERY:", "QUERY="] {
        if let Some(position) = upper.find(marker) {
            let mut out = input[..position].trim_end().to_string();
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("[query]");
            return out;
        }
    }
    input.to_string()
}

/// Content-free text for warnings, advice messages and error logs.
///
/// Removes SQL/query bodies, absolute paths and URLs, collapses control
/// characters/whitespace and caps the result. It is deliberately conservative:
/// over-redaction is acceptable, a leak is not.
pub fn sanitize_text(input: &str, max_chars: usize) -> String {
    let input = redact_sql(input.trim());
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    let mut last_was_space = false;
    while index < chars.len() {
        // URL: `scheme://...` (also catches `surrealkv://C:/...`).
        if index + 2 < chars.len()
            && chars[index] == ':'
            && chars[index + 1] == '/'
            && chars[index + 2] == '/'
        {
            out.push_str("<url>");
            index += 3;
            while index < chars.len()
                && !chars[index].is_whitespace()
                && !matches!(chars[index], '"' | '\'' | ')' | ']' | '}' | ',' | ';')
            {
                index += 1;
            }
            last_was_space = false;
            continue;
        }
        // Windows drive path `C:\...` / `C:/...`.
        if index + 2 < chars.len()
            && chars[index].is_ascii_alphabetic()
            && chars[index + 1] == ':'
            && matches!(chars[index + 2], '\\' | '/')
            && (index == 0
                || !(chars[index - 1].is_ascii_alphanumeric()
                    || matches!(chars[index - 1], '.' | '_' | '-')))
        {
            out.push_str("<path>");
            index += 3;
            while index < chars.len()
                && !chars[index].is_whitespace()
                && !matches!(chars[index], '"' | '\'' | ')' | ']' | '}' | ',' | ';')
            {
                index += 1;
            }
            last_was_space = false;
            continue;
        }
        // UNC path `\\server\share`.
        if index + 1 < chars.len() && chars[index] == '\\' && chars[index + 1] == '\\' {
            out.push_str("<path>");
            index += 2;
            while index < chars.len()
                && !chars[index].is_whitespace()
                && !matches!(chars[index], '"' | '\'' | ')' | ']' | '}' | ',' | ';')
            {
                index += 1;
            }
            last_was_space = false;
            continue;
        }
        // POSIX absolute path. Only known roots, so a normal `a/b` survives.
        if chars[index] == '/' {
            let rest: String = chars[index..].iter().take(12).collect();
            let posix = [
                "/Users/",
                "/home/",
                "/root/",
                "/var/",
                "/tmp/",
                "/mnt/",
                "/opt/",
                "/etc/",
                "/private/",
                "/usr/",
                "/srv/",
                "/data/",
            ]
            .iter()
            .any(|prefix| rest.starts_with(prefix));
            let previous_is_word = index > 0
                && (chars[index - 1].is_ascii_alphanumeric()
                    || matches!(chars[index - 1], '.' | '_' | '-'));
            if posix && !previous_is_word {
                out.push_str("<path>");
                index += 1;
                while index < chars.len()
                    && !chars[index].is_whitespace()
                    && !matches!(chars[index], '"' | '\'' | ')' | ']' | '}' | ',' | ';')
                {
                    index += 1;
                }
                last_was_space = false;
                continue;
            }
        }
        let ch = chars[index];
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() && !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = false;
        }
        index += 1;
    }
    let out = out.trim().to_string();
    if out.chars().count() <= max_chars {
        out
    } else {
        let mut truncated: String = out.chars().take(max_chars.saturating_sub(3)).collect();
        truncated.push_str("...");
        truncated
    }
}

/// Keeps a metric label value a known, bounded token. Unknown `kind` values,
/// rule ids, sections and project keys are dropped; every value must be a
/// single token (no whitespace, paths or free-form text).
pub fn sanitize_label_value(key: MetricLabelKey, value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > MAX_LABEL_VALUE_CHARS {
        return None;
    }
    match key {
        MetricLabelKey::Kind => MEMORY_KINDS
            .iter()
            .find(|kind| kind.eq_ignore_ascii_case(value))
            .map(|kind| (*kind).to_string()),
        MetricLabelKey::Rule => AdviceRuleId::parse(value).map(|rule| rule.as_str().to_string()),
        MetricLabelKey::Section => {
            HealthSection::parse(value).map(|section| section.as_str().to_string())
        }
        MetricLabelKey::Project => is_safe_project_key(value).then_some(value.to_string()),
        MetricLabelKey::Model => is_safe_token(value, &['/', ':', '@', '+'], MAX_LABEL_VALUE_CHARS)
            .then_some(value.to_string()),
        MetricLabelKey::Actor => {
            is_safe_token(value, &['@', '+'], MAX_LABEL_VALUE_CHARS).then_some(value.to_string())
        }
        MetricLabelKey::Source => {
            is_safe_name_token(value, &[':'], MAX_LABEL_VALUE_CHARS).then_some(value.to_string())
        }
        MetricLabelKey::Version => {
            is_safe_token(value, &['+'], MAX_LABEL_VALUE_CHARS).then_some(value.to_string())
        }
        MetricLabelKey::Status | MetricLabelKey::Op => {
            is_safe_name_token(value, &[], MAX_LABEL_VALUE_CHARS).then_some(value.to_string())
        }
        MetricLabelKey::Table
        | MetricLabelKey::Tool
        | MetricLabelKey::Provider
        | MetricLabelKey::Name => {
            is_safe_name_token(value, &[], MAX_LABEL_VALUE_CHARS).then_some(value.to_string())
        }
    }
}

fn sanitize_action_value(value: &str) -> Option<String> {
    let value = value.trim();
    if is_safe_token(value, &[':', '/', '@', '+', '='], 120) {
        Some(value.to_string())
    } else {
        None
    }
}

macro_rules! metric_names {
    ($( $variant:ident => $name:literal, $unit:ident, $scope:ident ),+ $(,)?) => {
        /// Closed metric vocabulary (WQ-14 spec section 5). An unknown name is
        /// rejected by serde and by [`MetricName::parse`].
        #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum MetricName {
            $( #[serde(rename = $name)] $variant, )+
        }

        impl MetricName {
            pub const ALL: &'static [MetricName] = &[ $( MetricName::$variant ),+ ];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $( MetricName::$variant => $name, )+
                }
            }

            /// The unit is a property of the name; callers never supply it.
            pub const fn unit(self) -> MetricUnit {
                match self {
                    $( MetricName::$variant => MetricUnit::$unit, )+
                }
            }

            /// Default scope of the metric (project metrics are still written
            /// with `scope='project'`; global metrics with `scope='global'`).
            pub const fn scope(self) -> HealthScope {
                match self {
                    $( MetricName::$variant => HealthScope::$scope, )+
                }
            }

            pub fn parse(value: &str) -> Option<Self> {
                match value {
                    $( $name => Some(MetricName::$variant), )+
                    _ => None,
                }
            }
        }

        impl fmt::Display for MetricName {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for MetricName {
            type Err = String;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                MetricName::parse(value).ok_or_else(|| format!("unknown metric name: {value}"))
            }
        }
    };
}

metric_names! {
    MemoryCurrentCount => "memory.current.count", Count, Project,
    MemoryNew30d => "memory.new.30d", Count, Project,
    MemoryByKindCount => "memory.by_kind.count", Count, Project,
    MemorySuperseded30d => "memory.superseded.30d", Count, Project,
    MemoryArchived30d => "memory.archived.30d", Count, Project,
    MemoryPendingReviewCount => "memory.pending_review.count", Count, Project,
    MemoryPendingReviewOldestDays => "memory.pending_review.oldest_days", Days, Project,
    MemoryObservationsBacklog => "memory.observations.backlog", Count, Project,
    MemoryClaimsGitCount => "memory.claims.git.count", Count, Project,
    MemoryRulesSynthesized30d => "memory.rules.synthesized.30d", Count, Project,
    GitIngestLagCommits => "git.ingest_lag_commits", Count, Project,
    GitIngestLagHours => "git.ingest_lag_hours", Hours, Project,
    UsageToolCallsCount => "usage.tool_calls.count", Count, Global,
    UsageToolErrorsRatio => "usage.tool_errors.ratio", Ratio, Global,
    UsageToolLatencyP95Ms => "usage.tool_latency.p95_ms", Ms, Global,
    UsageSearchCount => "usage.search.count", Count, Global,
    UsageSearchZeroResultRatio => "usage.search.zero_result.ratio", Ratio, Global,
    UsageRecallHitsPerSearch => "usage.recall.hits_per_search", Ratio, Global,
    UsageRecallDistinct30d => "usage.recall.distinct_30d", Count, Project,
    UsageExpandCount => "usage.expand.count", Count, Global,
    UsageSessionsCount => "usage.sessions.count", Count, Project,
    UsageActorSplit => "usage.actor.split", Ratio, Project,
    EfficacyRecallYieldRatio => "efficacy.recall_yield.ratio", Ratio, Project,
    EfficacyNeverAccessed90dRatio => "efficacy.never_accessed_90d.ratio", Ratio, Project,
    EfficacyCaptureAcceptRatio => "efficacy.capture.accept_ratio", Ratio, Project,
    EfficacyCaptureRejectRatio => "efficacy.capture.reject_ratio", Ratio, Project,
    // WQ-14 T1.5: sample size for the `capture_noise` rule (reviews in 30d).
    EfficacyCaptureReviewCount => "efficacy.capture.review_count", Count, Project,
    EfficacySupersedeRatio => "efficacy.supersede.ratio", Ratio, Project,
    EfficacyMergeCount => "efficacy.merge.count", Count, Project,
    EfficacyPromotionCount => "efficacy.promotion.count", Count, Project,
    EfficacyAmnesiaCount => "efficacy.amnesia.count", Count, Project,
    EfficacyStalenessRatio => "efficacy.staleness.ratio", Ratio, Project,
    EfficacyTokensPerAccepted => "efficacy.tokens_per_accepted", Ratio, Project,
    EfficacyRecallAgeMedianDays => "efficacy.recall_age_median_days", Days, Project,
    StorageDbBytes => "storage.db.bytes", Bytes, Global,
    StorageDbJournalBytes => "storage.db.journal_bytes", Bytes, Global,
    StorageDbGrowth7dRatio => "storage.db.growth_7d.ratio", Ratio, Global,
    StorageTableRows => "storage.table.rows", Count, Global,
    StorageReclaimableBytes => "storage.reclaimable.bytes", Bytes, Global,
    GitReposCount => "git.repos.count", Count, Global,
    GitCommitsCount => "git.commits.count", Count, Global,
    GitFilesCount => "git.files.count", Count, Global,
    GitChunksCount => "git.chunks.count", Count, Global,
    StorageLogBytes => "storage.log.bytes", Bytes, Global,
    RuntimeDbLatencyMs => "runtime.db.latency_ms", Ms, Global,
    RuntimeSidecarUp => "runtime.sidecar.up", Count, Global,
    RuntimeSidecarRestarts => "runtime.sidecar.restarts", Count, Global,
    // WQ-14 T1.5: dynamics shadow age/volume for `dynamics_shadow_stale`.
    // WQ-9 does not expose a mode timestamp yet; the rule stays dormant until
    // the probe fills these, instead of inferring a false age.
    DynamicsShadowAgeDays => "dynamics.shadow.age_days", Days, Global,
    DynamicsShadowEvents => "dynamics.shadow.events", Count, Global,
    RuntimeTasksQueued => "runtime.tasks.queued", Count, Global,
    RuntimeTasksRunning => "runtime.tasks.running", Count, Global,
    RuntimeTasksFailed => "runtime.tasks.failed", Count, Global,
    // WQ-14 T1.5: ingest failure counter for the `ingest_failure` rule. The
    // probe source lands with the ingest telemetry; absent today, the rule is
    // dormant rather than matching unrelated task failures.
    RuntimeIngestFailures24h => "runtime.ingest.failures_24h", Count, Global,
    RuntimeTasksOldestQueuedSecs => "runtime.tasks.oldest_queued_secs", Seconds, Global,
    AiCallsCount => "ai.calls.count", Count, Global,
    AiErrorsRatio => "ai.errors.ratio", Ratio, Global,
    AiFallbackCount => "ai.fallback.count", Count, Global,
    AiLatencyP50Ms => "ai.latency.p50_ms", Ms, Global,
    AiLatencyP95Ms => "ai.latency.p95_ms", Ms, Global,
    AiTokensCount => "ai.tokens.count", Count, Global,
    AiUsd => "ai.usd", Usd, Global,
    AiCacheHitRatio => "ai.cache.hit_ratio", Ratio, Global,
    // WQ-14 T2.1: direct-effect audit metric for `auto_safe` actions. The
    // rule metric verdict is measured by the +1/+7 day rollup; the immediate
    // outcome records the rows the action touched.
    HealthActionRows => "health.action.rows", Count, Global,
}

macro_rules! advice_rule_ids {
    ($( $variant:ident => $name:literal ),+ $(,)?) => {
        /// Closed advice rule ids (WQ-14 spec section 8.5). Thresholds are
        /// data/config, not code.
        #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum AdviceRuleId {
            $( #[serde(rename = $name)] $variant, )+
        }

        impl AdviceRuleId {
            pub const ALL: &'static [AdviceRuleId] = &[ $( AdviceRuleId::$variant ),+ ];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $( AdviceRuleId::$variant => $name, )+
                }
            }

            pub fn parse(value: &str) -> Option<Self> {
                match value {
                    $( $name => Some(AdviceRuleId::$variant), )+
                    _ => None,
                }
            }
        }

        impl fmt::Display for AdviceRuleId {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for AdviceRuleId {
            type Err = String;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                AdviceRuleId::parse(value).ok_or_else(|| format!("unknown advice rule: {value}"))
            }
        }
    };
}

advice_rule_ids! {
    StorageGrowth => "storage_growth",
    ReviewBacklog => "review_backlog",
    CaptureNoise => "capture_noise",
    DeadMemory => "dead_memory",
    StaleIndex => "stale_index",
    IngestFailure => "ingest_failure",
    AiDegraded => "ai_degraded",
    TaskStuck => "task_stuck",
    DbLatency => "db_latency",
    LogUnbounded => "log_unbounded",
    DynamicsShadowStale => "dynamics_shadow_stale",
}

/// Lifecycle of a persisted advice row.
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum AdviceStatus {
    #[default]
    Open,
    Acknowledged,
    Applied,
    Dismissed,
    Expired,
}

impl AdviceStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            AdviceStatus::Open => "open",
            AdviceStatus::Acknowledged => "acknowledged",
            AdviceStatus::Applied => "applied",
            AdviceStatus::Dismissed => "dismissed",
            AdviceStatus::Expired => "expired",
        }
    }

    /// Case-insensitive parse; unknown values return `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "open" => Some(AdviceStatus::Open),
            "acknowledged" => Some(AdviceStatus::Acknowledged),
            "applied" => Some(AdviceStatus::Applied),
            "dismissed" => Some(AdviceStatus::Dismissed),
            "expired" => Some(AdviceStatus::Expired),
            _ => None,
        }
    }
}

/// Whitelisted `auto_safe` actions (WQ-14 spec section 9.1).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum HealthActionKind {
    PruneExpiredCaches,
    PruneAccessLog,
    PruneHealthSamples,
    RequeueExpiredTasks,
    IncrementalIngest,
    Manual,
}

impl HealthActionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            HealthActionKind::PruneExpiredCaches => "prune_expired_caches",
            HealthActionKind::PruneAccessLog => "prune_access_log",
            HealthActionKind::PruneHealthSamples => "prune_health_samples",
            HealthActionKind::RequeueExpiredTasks => "requeue_expired_tasks",
            HealthActionKind::IncrementalIngest => "incremental_ingest",
            HealthActionKind::Manual => "manual",
        }
    }

    /// Only these actions may ever be executed by the `auto_safe` executor.
    pub const fn is_auto_safe(self) -> bool {
        matches!(
            self,
            HealthActionKind::PruneExpiredCaches
                | HealthActionKind::PruneAccessLog
                | HealthActionKind::PruneHealthSamples
                | HealthActionKind::RequeueExpiredTasks
                | HealthActionKind::IncrementalIngest
        )
    }
}

/// Concrete action attached to an advice. `args` is deliberately a string map
/// so no typed secret or content can be smuggled in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthAction {
    pub kind: HealthActionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<String, String>,
}

impl HealthAction {
    pub fn new(kind: HealthActionKind) -> Self {
        HealthAction {
            kind,
            tool: None,
            command: None,
            args: BTreeMap::new(),
        }
    }
}

/// Verdict of an applied advice, measured by the rollup.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum OutcomeVerdict {
    Improved,
    Unchanged,
    Worse,
    Unknown,
}

impl OutcomeVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            OutcomeVerdict::Improved => "improved",
            OutcomeVerdict::Unchanged => "unchanged",
            OutcomeVerdict::Worse => "worse",
            OutcomeVerdict::Unknown => "unknown",
        }
    }
}

/// Before/after audit for an applied advice (content-free: one metric, three
/// numbers, a verdict and the actor).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthOutcome {
    pub metric: MetricName,
    pub before: f64,
    pub after: f64,
    pub delta: f64,
    pub verdict: OutcomeVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_by: Option<String>,
    /// WQ-14 T2.3: the rollup stage that measured this outcome (`"1d"` or
    /// `"7d"`). Absent on the apply-time audit. The stage marker is what makes
    /// a repeated rollup idempotent: a stage is measured and applied once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// WQ-14 T2.3: when the rollup wrote the measured verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_at: Option<String>,
}

/// One sample of a closed metric.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MetricSample {
    pub name: MetricName,
    pub value: f64,
    pub unit: MetricUnit,
    pub scope: HealthScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<MetricLabelKey, String>,
    pub sampled_at: String,
}

impl MetricSample {
    /// Builds a sample with the unit and default scope derived from the name.
    /// The caller may still override `scope` (a project metric can be sampled
    /// globally for a team rollup) and add closed-key labels.
    pub fn new(name: MetricName, value: f64, sampled_at: impl Into<String>) -> Self {
        MetricSample {
            name,
            value,
            unit: name.unit(),
            scope: name.scope(),
            project: None,
            labels: BTreeMap::new(),
            sampled_at: sampled_at.into(),
        }
    }

    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    pub fn with_label(mut self, key: MetricLabelKey, value: impl Into<String>) -> Self {
        if let Some(value) = sanitize_label_value(key, &value.into()) {
            self.labels.insert(key, value);
        }
        self
    }

    /// Drops an unsafe project and every non-token/unknown label value. Called
    /// at the write and read boundaries so a legacy/corrupt row cannot carry
    /// free-form content into a surface.
    pub fn sanitize(&mut self) {
        if let Some(project) = &self.project {
            if !is_safe_project_key(project) {
                self.project = None;
            }
        }
        let labels = std::mem::take(&mut self.labels);
        self.labels = labels
            .into_iter()
            .filter_map(|(key, value)| sanitize_label_value(key, &value).map(|value| (key, value)))
            .collect();
        if !is_safe_timestamp(&self.sampled_at) {
            self.sampled_at = now_rfc3339();
        }
    }
}

/// Serialized snapshot payload. Sections are closed and each value is a list
/// of closed metrics, so the snapshot cannot carry free-form content.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthSnapshot {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub generated_at: String,
    pub scope: HealthScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub status: HealthStatus,
    pub version: String,
    pub role: String,
    pub uptime_secs: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sections: BTreeMap<HealthSection, Vec<MetricSample>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

const fn default_schema_version() -> u32 {
    HEALTH_SCHEMA_VERSION
}

impl HealthSnapshot {
    pub fn new(
        scope: HealthScope,
        project: Option<String>,
        status: HealthStatus,
        version: impl Into<String>,
        role: impl Into<String>,
        uptime_secs: u64,
    ) -> Self {
        HealthSnapshot {
            schema_version: HEALTH_SCHEMA_VERSION,
            generated_at: now_rfc3339(),
            scope,
            project,
            status,
            version: version.into(),
            role: role.into(),
            uptime_secs,
            sections: BTreeMap::new(),
            warnings: Vec::new(),
        }
    }

    pub fn push(&mut self, section: HealthSection, sample: MetricSample) {
        self.sections.entry(section).or_default().push(sample);
    }

    pub fn section(&self, section: HealthSection) -> &[MetricSample] {
        self.sections
            .get(&section)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn is_empty(&self) -> bool {
        self.sections.values().all(Vec::is_empty)
    }

    pub fn warn(&mut self, warning: impl Into<String>) {
        let warning = sanitize_text(&warning.into(), MAX_WARNING_CHARS);
        if !warning.is_empty() {
            self.warnings.push(warning);
        }
    }

    /// Sanitizes every free string at the snapshot boundary: project keys,
    /// warnings, metric labels/projects/timestamps, role and version. The
    /// closed sections/metric names are already safe by type.
    pub fn sanitize(&mut self) {
        if let Some(project) = &self.project {
            if !is_safe_project_key(project) {
                self.project = None;
            }
        }
        self.warnings = self
            .warnings
            .iter()
            .map(|warning| sanitize_text(warning, MAX_WARNING_CHARS))
            .filter(|warning| !warning.is_empty())
            .collect();
        if !is_safe_token(&self.role, &[], 32) {
            self.role = "unknown".to_string();
        }
        if !is_safe_token(&self.version, &['+'], 32) {
            self.version = "unknown".to_string();
        }
        if !is_safe_timestamp(&self.generated_at) {
            self.generated_at = now_rfc3339();
        }
        for samples in self.sections.values_mut() {
            for sample in samples {
                sample.sanitize();
            }
        }
    }

    /// Worst status implied by the samples is intentionally not computed here:
    /// the collector owns that policy. This helper is for surfaces that need
    /// the highest severity among a list of advice.
    pub fn worst_severity(advice: &[HealthAdvice]) -> Option<Severity> {
        advice.iter().map(|item| item.severity).max()
    }
}

/// Persisted advice row (WQ-14 spec section 6.3). `dedupe_key` is deterministic
/// (`sha256(rule|scope|project|window)[..32]`) and is owned by the advice
/// engine; the contract only carries it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthAdvice {
    pub rule: AdviceRuleId,
    pub severity: Severity,
    #[serde(default)]
    pub status: AdviceStatus,
    pub scope: HealthScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub dedupe_key: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub evidence: BTreeMap<MetricName, f64>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<HealthAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<HealthOutcome>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Optional user-supplied audit note from an explicit ack/dismiss/apply.
    /// Never generated by the collector; bounded to one line by the lifecycle
    /// wrappers (T2.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl HealthAdvice {
    pub fn new(
        rule: AdviceRuleId,
        severity: Severity,
        scope: HealthScope,
        project: Option<String>,
        dedupe_key: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let now = now_rfc3339();
        HealthAdvice {
            rule,
            severity,
            status: AdviceStatus::Open,
            scope,
            project,
            dedupe_key: dedupe_key.into(),
            evidence: BTreeMap::new(),
            message: message.into(),
            action: None,
            outcome: None,
            created_at: now.clone(),
            updated_at: now,
            applied_at: None,
            expires_at: None,
            note: None,
        }
    }

    pub fn with_evidence(mut self, metric: MetricName, value: f64) -> Self {
        self.evidence.insert(metric, value);
        self
    }

    pub fn with_action(mut self, action: HealthAction) -> Self {
        self.action = Some(action);
        self
    }

    /// Sanitizes the free strings of a persisted advice row. The collector
    /// writes safe values; this guards a legacy/corrupt row read from the DB.
    /// The explicit user `note` is intentionally preserved (it is shown only
    /// on the explicit Settings/CLI surfaces, never on the LLM payloads).
    pub fn sanitize(&mut self) {
        if let Some(project) = &self.project {
            if !is_safe_project_key(project) {
                self.project = None;
            }
        }
        self.message = sanitize_text(&self.message, MAX_ADVICE_MESSAGE_CHARS);
        if self.message.is_empty() {
            self.message = format!("{}: advice available", self.rule);
        }
        if !is_safe_token(&self.dedupe_key, &[':', '_'], MAX_LABEL_VALUE_CHARS) {
            self.dedupe_key = String::new();
        }
        if let Some(action) = &mut self.action {
            if let Some(tool) = &action.tool {
                if !is_safe_token(tool, &[], 64) {
                    action.tool = None;
                }
            }
            if let Some(command) = &action.command {
                let command = sanitize_text(command, 120);
                action.command = (!command.is_empty()).then_some(command);
            }
            action.args = std::mem::take(&mut action.args)
                .into_iter()
                .filter_map(|(key, value)| {
                    let key = key.trim().to_string();
                    if !is_safe_token(&key, &[], 32) {
                        return None;
                    }
                    sanitize_action_value(&value).map(|value| (key, value))
                })
                .collect();
        }
        if let Some(outcome) = &mut self.outcome {
            if let Some(applied_by) = &outcome.applied_by {
                if !is_safe_token(applied_by, &[], 32) {
                    outcome.applied_by = None;
                }
            }
            if let Some(stage) = &outcome.stage {
                if !is_safe_token(stage, &[], 8) {
                    outcome.stage = None;
                }
            }
            if let Some(measured_at) = &outcome.measured_at {
                if !is_safe_timestamp(measured_at) {
                    outcome.measured_at = None;
                }
            }
        }
        if !is_safe_timestamp(&self.created_at) {
            self.created_at = now_rfc3339();
        }
        if !is_safe_timestamp(&self.updated_at) {
            self.updated_at = self.created_at.clone();
        }
        if let Some(applied_at) = &self.applied_at {
            if !is_safe_timestamp(applied_at) {
                self.applied_at = None;
            }
        }
        if let Some(expires_at) = &self.expires_at {
            if !is_safe_timestamp(expires_at) {
                self.expires_at = None;
            }
        }
    }
}

/// WQ-14 T1.5 - per-rule hysteresis/cooldown state persisted in
/// `system:health.health_state`. One entry per `(rule, scope, project)`; the
/// map key is `rule|scope|project` and is content-free.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AdviceRuleState {
    /// The condition is currently in its triggered (advice-open) state.
    #[serde(default)]
    pub active: bool,
    /// Consecutive evaluations above the trigger threshold.
    #[serde(default)]
    pub consecutive: u32,
    /// Consecutive evaluations below every clear threshold.
    #[serde(default)]
    pub clear_consecutive: u32,
    /// Last observed value of the primary trigger metric.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_value: Option<f64>,
    /// When the last advice row was created for this key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fired_at: Option<String>,
    /// No new bucket may open before this instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<String>,
    /// Start of the daily bucket currently being evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_start: Option<String>,
    /// Adaptive confidence (1.0 until the T2.1/rollup outcome loop updates it).
    #[serde(default = "default_confidence")]
    pub confidence: f64,
}

fn default_confidence() -> f64 {
    1.0
}

impl Default for AdviceRuleState {
    fn default() -> Self {
        AdviceRuleState {
            active: false,
            consecutive: 0,
            clear_consecutive: 0,
            last_value: None,
            last_fired_at: None,
            cooldown_until: None,
            window_start: None,
            confidence: 1.0,
        }
    }
}

/// WQ-14 T2.3 - one metric's statistics over the rollup window (rolling
/// 24 h). Numbers only, closed metric name: no raw content.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthMetricStats {
    pub count: u64,
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    /// Newest sample in the window; the delta `current` value.
    pub last: f64,
}

/// WQ-14 T2.3 - 7 d/30 d delta for one metric, computed from
/// `metric_sample`. `ratio_*` is relative to the baseline and absent when the
/// baseline is zero.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthMetricDelta {
    pub current: f64,
    pub d7: f64,
    pub d30: f64,
    pub delta_7d: f64,
    pub delta_30d: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio_7d: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio_30d: Option<f64>,
}

/// WQ-14 T2.3 - one UTC-day trend point (daily mean of a headline metric).
/// This is the bounded series Settings can chart without scanning
/// `metric_sample`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthTrendPoint {
    pub day: String,
    pub count: u64,
    pub mean: f64,
    pub min: f64,
    pub max: f64,
}

fn default_rollup_window_days() -> u32 {
    30
}

/// WQ-14 T2.3 - the daily rollup persisted in
/// `system:health.health_state.rollup`. Every map is keyed by the closed
/// [`MetricName`] vocabulary; the whole object is bounded (63 metrics, 30
/// daily trend points for the Settings headline metrics).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HealthRollup {
    pub generated_at: String,
    /// UTC date of the rollup (`YYYY-MM-DD`).
    pub day: String,
    #[serde(default = "default_rollup_window_days")]
    pub window_days: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<MetricName, HealthMetricStats>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deltas: BTreeMap<MetricName, HealthMetricDelta>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub trend: BTreeMap<MetricName, Vec<HealthTrendPoint>>,
    /// `(current - baseline_7d) / baseline_7d` for `storage.db.bytes`, the
    /// metric the `storage_growth` rule calls `storage.db.growth_7d.ratio`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growth_7d_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growth_30d_ratio: Option<f64>,
    /// Rule state keys (`rule|scope|project`) whose measured confidence fell
    /// below 0.3: the executor degrades them to `advise`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded_rules: Vec<String>,
}

/// WQ-14 T1.5 - the whole `system:health.health_state` object: the engine
/// dry-run flag plus the per-key rule states. Additive and content-free.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HealthAdviceState {
    /// `health.advice.dry_run` at the last evaluation; T2.1 reads it before
    /// executing any action.
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub rules: BTreeMap<String, AdviceRuleState>,
    /// WQ-14 T2.3 daily rollup. Additive; preserved by the advice evaluator
    /// when it rewrites `health_state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollup: Option<HealthRollup>,
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_names_are_closed_unique_and_parseable() {
        assert_eq!(
            MetricName::ALL.len(),
            63,
            "closed vocabulary changed: update the spec register/docs"
        );
        let mut seen = std::collections::BTreeSet::new();
        for name in MetricName::ALL {
            assert!(seen.insert(name.as_str()), "duplicate metric {}", name);
            assert_eq!(MetricName::parse(name.as_str()), Some(*name));
            assert_eq!(name.unit(), name.unit());
            assert_eq!(name.to_string(), name.as_str());
        }
        assert!(MetricName::parse("memory.current.count").is_some());
        assert!(MetricName::parse("memory.current.content").is_none());
        assert!(MetricName::parse("").is_none());
    }

    #[test]
    fn metric_units_are_derived_from_the_name() {
        assert_eq!(MetricName::MemoryCurrentCount.unit(), MetricUnit::Count);
        assert_eq!(MetricName::StorageDbBytes.unit(), MetricUnit::Bytes);
        assert_eq!(MetricName::RuntimeDbLatencyMs.unit(), MetricUnit::Ms);
        assert_eq!(MetricName::AiUsd.unit(), MetricUnit::Usd);
        assert_eq!(MetricName::AiErrorsRatio.unit(), MetricUnit::Ratio);
        assert_eq!(MetricName::AiTokensCount.unit(), MetricUnit::Count);
        assert_eq!(
            MetricName::RuntimeTasksOldestQueuedSecs.unit(),
            MetricUnit::Seconds
        );
        assert_eq!(
            MetricName::MemoryPendingReviewOldestDays.unit(),
            MetricUnit::Days
        );
        assert_eq!(MetricName::GitIngestLagHours.unit(), MetricUnit::Hours);
    }

    #[test]
    fn metric_scopes_are_derived_from_the_name() {
        assert_eq!(MetricName::MemoryCurrentCount.scope(), HealthScope::Project);
        assert_eq!(MetricName::StorageDbBytes.scope(), HealthScope::Global);
        assert_eq!(MetricName::AiUsd.scope(), HealthScope::Global);
    }

    #[test]
    fn advice_rule_ids_are_closed_and_parseable() {
        let mut seen = std::collections::BTreeSet::new();
        for rule in AdviceRuleId::ALL {
            assert!(seen.insert(rule.as_str()), "duplicate rule {}", rule);
            assert_eq!(AdviceRuleId::parse(rule.as_str()), Some(*rule));
        }
        assert!(AdviceRuleId::parse("storage_growth").is_some());
        assert!(AdviceRuleId::parse("storage_growth_v2").is_none());
    }

    #[test]
    fn severity_and_status_parse_case_insensitively() {
        assert_eq!(Severity::parse("WARN"), Some(Severity::Warn));
        assert_eq!(Severity::parse("error"), Some(Severity::Error));
        assert_eq!(Severity::parse("fatal"), None);
        assert_eq!(
            HealthStatus::parse("DEGRADED"),
            Some(HealthStatus::Degraded)
        );
        assert_eq!(
            HealthAdviceMode::parse("AUTO_SAFE"),
            Some(HealthAdviceMode::AutoSafe)
        );
        assert_eq!(HealthAdviceMode::parse("autosafe"), None);
    }

    #[test]
    fn snapshot_serde_roundtrip_is_additive() {
        let mut snapshot = HealthSnapshot::new(
            HealthScope::Global,
            None,
            HealthStatus::Ok,
            "0.3.0",
            "all",
            42,
        );
        snapshot.push(
            HealthSection::Memory,
            MetricSample::new(MetricName::MemoryCurrentCount, 12.0, "2026-11-29T10:00:00Z")
                .with_project("ibis-assistant")
                .with_label(MetricLabelKey::Kind, "fact"),
        );
        snapshot.warn("db latency high");

        let json = serde_json::to_string(&snapshot).expect("snapshot serializes");
        assert!(json.contains("\"memory.current.count\""));
        assert!(json.contains("\"schema_version\":1"));
        let back: HealthSnapshot = serde_json::from_str(&json).expect("snapshot deserializes");
        assert_eq!(back, snapshot);
        assert_eq!(back.schema_version, HEALTH_SCHEMA_VERSION);
    }

    #[test]
    fn snapshot_rejects_unknown_metric_names() {
        let json = r#"{
            "generated_at": "2026-11-29T10:00:00Z",
            "scope": "global",
            "status": "ok",
            "version": "0.3.0",
            "role": "all",
            "uptime_secs": 1,
            "sections": {
                "memory": [{
                    "name": "memory.query.text",
                    "value": 1.0,
                    "unit": "count",
                    "scope": "project",
                    "sampled_at": "2026-11-29T10:00:00Z"
                }]
            }
        }"#;
        let error = serde_json::from_str::<HealthSnapshot>(json).unwrap_err();
        assert!(error.to_string().contains("unknown variant"));
    }

    #[test]
    fn advice_roundtrip_keeps_evidence_and_outcome_content_free() {
        let mut advice = HealthAdvice::new(
            AdviceRuleId::ReviewBacklog,
            Severity::Warn,
            HealthScope::Project,
            Some("ibis-assistant".into()),
            "abc123",
            "63 pending, oldest 21d",
        )
        .with_evidence(MetricName::MemoryPendingReviewCount, 63.0)
        .with_action(HealthAction::new(HealthActionKind::Manual));
        advice.outcome = Some(HealthOutcome {
            metric: MetricName::MemoryPendingReviewCount,
            before: 63.0,
            after: 12.0,
            delta: -51.0,
            verdict: OutcomeVerdict::Improved,
            applied_by: Some("auto_safe".into()),
            stage: Some("7d".into()),
            measured_at: Some("2026-12-08T10:00:00Z".into()),
        });
        let json = serde_json::to_string(&advice).expect("advice serializes");
        let back: HealthAdvice = serde_json::from_str(&json).expect("advice deserializes");
        assert_eq!(back, advice);
        assert!(json.contains("memory.pending_review.count"));
        assert!(!json.contains("query"));
    }

    #[test]
    fn auto_safe_whitelist_excludes_manual() {
        assert!(HealthActionKind::PruneExpiredCaches.is_auto_safe());
        assert!(HealthActionKind::RequeueExpiredTasks.is_auto_safe());
        assert!(HealthActionKind::IncrementalIngest.is_auto_safe());
        assert!(!HealthActionKind::Manual.is_auto_safe());
    }

    #[test]
    fn advice_state_defaults_are_stable() {
        let state = HealthAdviceState::default();
        assert!(!state.dry_run);
        assert!(state.rules.is_empty());
        let rule = AdviceRuleState::default();
        assert_eq!(rule.confidence, 1.0);
        assert!(!rule.active);
        // Older payloads without `confidence` still decode with the default.
        let decoded: AdviceRuleState =
            serde_json::from_str(r#"{"active":true,"consecutive":1}"#).expect("decode");
        assert_eq!(decoded.confidence, 1.0);
        assert!(decoded.active);
        // Older payloads without the T2.3 rollup still decode.
        assert!(state.rollup.is_none());
    }

    #[test]
    fn metric_label_keys_are_closed_and_parseable() {
        for key in [
            MetricLabelKey::Table,
            MetricLabelKey::Tool,
            MetricLabelKey::Kind,
            MetricLabelKey::Status,
            MetricLabelKey::Provider,
            MetricLabelKey::Model,
            MetricLabelKey::Name,
            MetricLabelKey::Actor,
            MetricLabelKey::Project,
            MetricLabelKey::Rule,
            MetricLabelKey::Source,
            MetricLabelKey::Section,
            MetricLabelKey::Op,
            MetricLabelKey::Version,
        ] {
            assert_eq!(MetricLabelKey::parse(key.as_str()), Some(key));
        }
        assert_eq!(MetricLabelKey::parse("query"), None);
        assert_eq!(MetricLabelKey::parse(""), None);
    }

    #[test]
    fn sanitize_text_redacts_paths_urls_sql_and_control_chars() {
        let windows = sanitize_text(
            "db ping failed at C:\\Users\\fabio\\secret\\marker.rs after 3 ms",
            MAX_WARNING_CHARS,
        );
        assert!(!windows.contains("fabio"), "{windows}");
        assert!(windows.contains("<path>"), "{windows}");
        let posix = sanitize_text("open /home/fabio/secret/marker.rs failed", 200);
        assert!(!posix.contains("marker.rs"), "{posix}");
        assert!(posix.contains("<path>"), "{posix}");
        let url = sanitize_text("connect surrealkv://C:/Users/fabio/db failed", 200);
        assert!(!url.contains("fabio"), "{url}");
        assert!(url.contains("<url>"), "{url}");
        let sql = sanitize_text(
            "parse error near SELECT * FROM memory WHERE content = 'secret body'",
            200,
        );
        assert!(!sql.contains("secret body"), "{sql}");
        assert!(sql.ends_with("[sql]"), "{sql}");
        let query = sanitize_text("query: how do I rotate the pricing key", 200);
        assert_eq!(query, "[query]");
        let control = sanitize_text("a\n\tb\u{7f}c", 200);
        assert_eq!(control, "a b c");
        assert!(sanitize_text(&"x".repeat(300), 20).chars().count() <= 20);
    }

    #[test]
    fn label_values_are_closed_and_bounded() {
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Kind, "FACT"),
            Some("fact".to_string())
        );
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Kind, "secret kind"),
            None
        );
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Kind, "marker_kind_7d1e"),
            None
        );
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Project, "ibis-assistant"),
            Some("ibis-assistant".to_string())
        );
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Project, "C:\\Users\\fabio"),
            None
        );
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Rule, "review_backlog"),
            Some("review_backlog".to_string())
        );
        assert_eq!(sanitize_label_value(MetricLabelKey::Rule, "nope"), None);
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Model, "deepseek-ai/DeepSeek-V4.1"),
            Some("deepseek-ai/DeepSeek-V4.1".to_string())
        );
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Tool, "secret query text"),
            None
        );
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Tool, "marker_file_8a4f.rs"),
            None,
            "a file name must not masquerade as a tool name"
        );
        assert_eq!(
            sanitize_label_value(MetricLabelKey::Tool, "memory_search"),
            Some("memory_search".to_string())
        );
    }

    #[test]
    fn snapshot_and_advice_sanitize_marker_secrets() {
        let mut snapshot = HealthSnapshot::new(
            HealthScope::Project,
            Some("C:\\Users\\fabio\\secret".to_string()),
            HealthStatus::Degraded,
            "0.3.0",
            "all",
            1,
        );
        let mut sample =
            MetricSample::new(MetricName::MemoryByKindCount, 1.0, "2026-11-30T10:00:00Z")
                .with_project("C:\\Users\\fabio\\secret");
        sample.labels.insert(
            MetricLabelKey::Kind,
            "secret memory content marker".to_string(),
        );
        sample
            .labels
            .insert(MetricLabelKey::Tool, "secret query text".to_string());
        snapshot.push(HealthSection::Memory, sample);
        snapshot.warn("db ping failed at C:\\Users\\fabio\\secret\\marker.rs");
        snapshot.warn("query: how do I rotate the pricing key");
        snapshot.sanitize();
        let rendered = serde_json::to_string(&snapshot).expect("snapshot");
        assert!(!rendered.contains("fabio"), "{rendered}");
        assert!(!rendered.contains("secret memory content"), "{rendered}");
        assert!(!rendered.contains("secret query text"), "{rendered}");
        assert!(!rendered.contains("rotate the pricing"), "{rendered}");
        assert!(rendered.contains("<path>"), "{rendered}");
        assert!(rendered.contains("[query]"), "{rendered}");
        assert!(snapshot.project.is_none());

        let mut advice = HealthAdvice::new(
            AdviceRuleId::StaleIndex,
            Severity::Warn,
            HealthScope::Project,
            Some("C:\\Users\\fabio\\secret".to_string()),
            "abc",
            "query: secret query text at C:\\Users\\fabio\\secret\\marker.rs",
        )
        .with_action(HealthAction {
            kind: HealthActionKind::Manual,
            tool: Some("secret query text".to_string()),
            command: Some("C:\\Users\\fabio\\secret\\run.ps1".to_string()),
            args: [
                (
                    "project".to_string(),
                    "C:\\Users\\fabio\\secret".to_string(),
                ),
                ("action".to_string(), "list".to_string()),
            ]
            .into_iter()
            .collect(),
        });
        advice.sanitize();
        let rendered = serde_json::to_string(&advice).expect("advice");
        assert!(!rendered.contains("fabio"), "{rendered}");
        assert!(!rendered.contains("secret query text"), "{rendered}");
        assert!(advice.project.is_none());
        assert!(advice
            .action
            .as_ref()
            .and_then(|action| action.tool.as_ref())
            .is_none());
        assert!(advice
            .action
            .as_ref()
            .is_some_and(|action| !action.args.contains_key("project")));
        assert!(advice.action.as_ref().is_some_and(|action| action
            .args
            .get("action")
            .map(String::as_str)
            == Some("list")));
    }

    #[test]
    fn project_keys_are_bounded_slugs() {
        assert!(is_safe_project_key("ibis-assistant"));
        assert!(is_safe_project_key("ibis.assistant_2"));
        assert!(!is_safe_project_key(""));
        assert!(!is_safe_project_key("C:\\Users\\fabio"));
        assert!(!is_safe_project_key("two words"));
        assert!(!is_safe_project_key(&"x".repeat(65)));
    }

    #[test]
    fn rollup_roundtrips_and_stays_content_free() {
        let mut rollup = HealthRollup {
            generated_at: "2026-11-30T00:00:00Z".into(),
            day: "2026-11-30".into(),
            window_days: 30,
            growth_7d_ratio: Some(0.25),
            growth_30d_ratio: Some(0.5),
            ..Default::default()
        };
        rollup.metrics.insert(
            MetricName::StorageDbBytes,
            HealthMetricStats {
                count: 96,
                min: 1.0,
                max: 2.0,
                mean: 1.5,
                p50: 1.5,
                p95: 1.9,
                last: 2.0,
            },
        );
        rollup.deltas.insert(
            MetricName::StorageDbBytes,
            HealthMetricDelta {
                current: 1.5,
                d7: 1.2,
                d30: 1.0,
                delta_7d: 0.3,
                delta_30d: 0.5,
                ratio_7d: Some(0.25),
                ratio_30d: Some(0.5),
            },
        );
        rollup.trend.insert(
            MetricName::StorageDbBytes,
            vec![HealthTrendPoint {
                day: "2026-11-30".into(),
                count: 96,
                mean: 1.5,
                min: 1.0,
                max: 2.0,
            }],
        );
        let json = serde_json::to_string(&rollup).expect("rollup serializes");
        let back: HealthRollup = serde_json::from_str(&json).expect("rollup deserializes");
        assert_eq!(back, rollup);
        assert!(json.contains("storage.db.bytes"));
        assert!(!json.contains("query"));
        assert!(!json.contains("content"));
    }
}
