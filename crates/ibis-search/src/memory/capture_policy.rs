//! WQ-12 T0.1 — resolved `memory.capture` policy.
//!
//! The raw block lives in [`ibis_core::config::MemoryCaptureConfig`]; this
//! module is the single place that turns it into the contract used by the
//! capture path:
//!
//! - `CaptureMode` is resolved once, and an unknown value falls back to
//!   `off` (a typo must never enable capture);
//! - caps are clamped to safe ranges with a warning, never a boot failure;
//! - the fast-path signal whitelist is canonicalized and unknown names are
//!   dropped with a warning;
//! - [`CapturePolicy::decide`] encodes the four modes from the spec:
//!   `full` always captures, `hybrid` always captures and uses the fast path
//!   only for priority, `signals` uses the fast path as a gate, `off` never
//!   captures.
//!
//! The harness readers (T0.3/T1.1) produce [`CaptureEvidence`]; they do not
//! re-implement any of these rules.

use std::collections::BTreeSet;

use ibis_core::config::{MemoryCaptureConfig, MemoryCaptureFastPathConfig};

/// Policy id shipped by WQ-12 T0.1 (spec §5.4).
pub const DEFAULT_POLICY_VERSION: &str = "capture_policy.v1";

/// Clamp ranges. They mirror the conservative bounds documented in
/// `docs/ai_and_settings.md`; out-of-range values warn and clamp.
pub mod limits {
    pub const MAX_DELTA_CHARS: (usize, usize) = (256, 1_000_000);
    pub const MAX_TURNS: (u32, u32) = (1, 200);
    pub const RETENTION_DAYS: (u64, u64) = (1, 3_650);
    pub const MIN_FILES_CHANGED: (u32, u32) = (0, 1_000);
    pub const MIN_TOOL_CALLS: (u32, u32) = (0, 10_000);
    pub const KEYWORDS: usize = 64;
    pub const KEYWORD_CHARS: usize = 64;
    pub const POLICY_VERSION_CHARS: usize = 64;
}

/// Capture mode (`memory.capture.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureMode {
    /// No capture at all (the staged default until T2.1).
    #[default]
    Off,
    /// Digest on every stop; immediate extraction.
    Full,
    /// Digest on every stop; fast path decides priority, not capture.
    Hybrid,
    /// The fast path is a gate (opt-in cost/privacy trade-off).
    Signals,
}

impl CaptureMode {
    /// Resolves the raw config value. Unknown/empty values warn and resolve
    /// to [`CaptureMode::Off`].
    pub fn resolve(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => CaptureMode::Off,
            "full" => CaptureMode::Full,
            "hybrid" => CaptureMode::Hybrid,
            "signals" => CaptureMode::Signals,
            other => {
                tracing::warn!(
                    "memory.capture.mode {other:?} is unknown; falling back to off \
                     (valid: off, full, hybrid, signals)"
                );
                CaptureMode::Off
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            CaptureMode::Off => "off",
            CaptureMode::Full => "full",
            CaptureMode::Hybrid => "hybrid",
            CaptureMode::Signals => "signals",
        }
    }

    /// `true` for every mode that can capture.
    pub fn is_enabled(self) -> bool {
        self != CaptureMode::Off
    }

    /// `full` and `hybrid` capture every stop; the fast path never skips.
    pub fn captures_every_stop(self) -> bool {
        matches!(self, CaptureMode::Full | CaptureMode::Hybrid)
    }

    /// `signals` is the only mode where the fast path is a gate.
    pub fn signals_gate(self) -> bool {
        self == CaptureMode::Signals
    }
}

/// Canonical fast-path signals (`capture_policy.v1`). The harness readers
/// map their semantic events onto these names; the config whitelist uses the
/// same vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CaptureSignal {
    FileEdit,
    TestRun,
    Build,
    Commit,
    Pr,
    ConfigChange,
    DependencyChange,
    SchemaMigration,
    UserCorrection,
    ExplicitIntent,
}

impl CaptureSignal {
    /// Resolves a config/reader token. Aliases keep old hooks working after
    /// a vocabulary rename; unknown tokens return `None` (the caller warns).
    pub fn resolve(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            // A create/delete is a file change: the fast-path vocabulary has
            // one `file_edit` arm, so both canonical events map onto it.
            "file_edit" | "fileedit" | "edit" | "file_create" | "file_delete" => {
                Some(CaptureSignal::FileEdit)
            }
            "test_run" | "testrun" | "test" | "tests" => Some(CaptureSignal::TestRun),
            "build" => Some(CaptureSignal::Build),
            "commit" => Some(CaptureSignal::Commit),
            "pr" | "pr_create" | "pr_merge" | "pull_request" => Some(CaptureSignal::Pr),
            "config_change" | "config" => Some(CaptureSignal::ConfigChange),
            "dependency_change" | "dependency" | "deps" => Some(CaptureSignal::DependencyChange),
            "schema_migration" | "migration" => Some(CaptureSignal::SchemaMigration),
            "user_correction" | "correction" => Some(CaptureSignal::UserCorrection),
            "explicit_intent" | "intent" => Some(CaptureSignal::ExplicitIntent),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            CaptureSignal::FileEdit => "file_edit",
            CaptureSignal::TestRun => "test_run",
            CaptureSignal::Build => "build",
            CaptureSignal::Commit => "commit",
            CaptureSignal::Pr => "pr",
            CaptureSignal::ConfigChange => "config_change",
            CaptureSignal::DependencyChange => "dependency_change",
            CaptureSignal::SchemaMigration => "schema_migration",
            CaptureSignal::UserCorrection => "user_correction",
            CaptureSignal::ExplicitIntent => "explicit_intent",
        }
    }
}

/// Harness-independent evidence a reader hands to the policy. Counts are
/// bounded by the reader; the policy only compares them with the thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureEvidence<'a> {
    /// Files created/modified/deleted in the session delta.
    pub files_changed: u32,
    /// Tool calls observed in the delta.
    pub tool_calls: u32,
    /// Whether the turn/session ended normally (not aborted).
    pub completed: bool,
    /// Canonical signals observed by the reader.
    pub signals: &'a [CaptureSignal],
}

impl Default for CaptureEvidence<'_> {
    fn default() -> Self {
        CaptureEvidence {
            files_changed: 0,
            tool_calls: 0,
            completed: true,
            signals: &[],
        }
    }
}

/// What the capture path should do with one delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureDecision {
    /// No digest (only possible in `off`/`signals`).
    Skip,
    /// Capture and extract now (or at the next immediate pass).
    FastPath,
    /// Capture now, extract in the bounded nightly/consolidation queue.
    Queued,
}

impl CaptureDecision {
    /// Stable value stored in `details.capture_priority` (WQ-12 T1.1).
    /// `Skip` never reaches storage; the other two are the fast/slow queue
    /// labels the consolidation pass can prioritize.
    pub fn as_str(self) -> &'static str {
        match self {
            CaptureDecision::Skip => "skip",
            CaptureDecision::FastPath => "fast",
            CaptureDecision::Queued => "queued",
        }
    }

    /// `true` when the decision writes a digest. `full`/`hybrid` always do;
    /// only `signals` (and `off`) can skip.
    pub fn captures(self) -> bool {
        !matches!(self, CaptureDecision::Skip)
    }
}

/// Resolved fast-path knobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureFastPathPolicy {
    pub min_files_changed: u32,
    pub min_tool_calls: u32,
    pub require_completed: bool,
    pub signals: Vec<CaptureSignal>,
}

/// Resolved `memory.capture` block. Cheap to clone and shared read-only by
/// the CLI, the harness hooks and the extraction branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturePolicy {
    pub mode: CaptureMode,
    pub max_delta_chars: usize,
    pub max_turns: u32,
    pub retention_days: u64,
    pub redact: bool,
    pub policy_version: String,
    pub fast_path: CaptureFastPathPolicy,
    pub keywords: Vec<String>,
}

impl Default for CapturePolicy {
    fn default() -> Self {
        CapturePolicy::from_config(&MemoryCaptureConfig::default())
    }
}

impl CapturePolicy {
    /// Clamps + canonicalizes the raw block. Every correction logs a warning;
    /// resolution never fails the boot.
    pub fn from_config(cfg: &MemoryCaptureConfig) -> Self {
        let mode = CaptureMode::resolve(&cfg.mode);
        let max_delta_chars = clamp_usize(
            cfg.max_delta_chars,
            limits::MAX_DELTA_CHARS.0,
            limits::MAX_DELTA_CHARS.1,
            16_000,
            "memory.capture.max_delta_chars",
        );
        let max_turns = clamp_u32(
            cfg.max_turns,
            limits::MAX_TURNS.0,
            limits::MAX_TURNS.1,
            12,
            "memory.capture.max_turns",
        );
        let retention_days = clamp_u64(
            cfg.retention_days,
            limits::RETENTION_DAYS.0,
            limits::RETENTION_DAYS.1,
            14,
            "memory.capture.retention_days",
        );
        let policy_version = bounded_policy_version(&cfg.policy_version);
        let fast_path = resolve_fast_path(&cfg.fast_path);
        let keywords = resolve_keywords(&cfg.keywords);

        CapturePolicy {
            mode,
            max_delta_chars,
            max_turns,
            retention_days,
            redact: cfg.redact,
            policy_version,
            fast_path,
            keywords,
        }
    }

    /// `true` when the mode can produce a digest at all.
    pub fn enabled(&self) -> bool {
        self.mode.is_enabled()
    }

    /// The fast path fires when the turn is completed (if required) and at
    /// least one configured arm matches: files changed, tool calls, or one
    /// canonical signal. A `0` threshold disables that arm.
    pub fn fast_path_matches(&self, evidence: &CaptureEvidence<'_>) -> bool {
        if self.fast_path.require_completed && !evidence.completed {
            return false;
        }
        let files_hit = self.fast_path.min_files_changed > 0
            && evidence.files_changed >= self.fast_path.min_files_changed;
        let calls_hit = self.fast_path.min_tool_calls > 0
            && evidence.tool_calls >= self.fast_path.min_tool_calls;
        let signal_hit = evidence
            .signals
            .iter()
            .any(|signal| self.fast_path.signals.contains(signal));
        files_hit || calls_hit || signal_hit
    }

    /// Maps the mode + evidence to the action the capture path takes. This is
    /// the only place that encodes the §4/§5 semantics:
    ///
    /// | mode | fast path matches | otherwise |
    /// |------|-------------------|-----------|
    /// | `off` | `Skip` | `Skip` |
    /// | `full` | `FastPath` | `FastPath` |
    /// | `hybrid` | `FastPath` | `Queued` |
    /// | `signals` | `FastPath` | `Skip` |
    pub fn decide(&self, evidence: &CaptureEvidence<'_>) -> CaptureDecision {
        match self.mode {
            CaptureMode::Off => CaptureDecision::Skip,
            CaptureMode::Full => CaptureDecision::FastPath,
            CaptureMode::Hybrid => {
                if self.fast_path_matches(evidence) {
                    CaptureDecision::FastPath
                } else {
                    CaptureDecision::Queued
                }
            }
            CaptureMode::Signals => {
                if self.fast_path_matches(evidence) {
                    CaptureDecision::FastPath
                } else {
                    CaptureDecision::Skip
                }
            }
        }
    }
}

fn resolve_fast_path(cfg: &MemoryCaptureFastPathConfig) -> CaptureFastPathPolicy {
    let min_files_changed = clamp_u32(
        cfg.min_files_changed,
        limits::MIN_FILES_CHANGED.0,
        limits::MIN_FILES_CHANGED.1,
        1,
        "memory.capture.fast_path.min_files_changed",
    );
    let min_tool_calls = clamp_u32(
        cfg.min_tool_calls,
        limits::MIN_TOOL_CALLS.0,
        limits::MIN_TOOL_CALLS.1,
        2,
        "memory.capture.fast_path.min_tool_calls",
    );
    let mut signals = Vec::with_capacity(cfg.signals.len());
    for raw in &cfg.signals {
        match CaptureSignal::resolve(raw) {
            Some(signal) => {
                if !signals.contains(&signal) {
                    signals.push(signal);
                }
            }
            None => tracing::warn!(
                "memory.capture.fast_path.signals: unknown signal {raw:?} dropped \
                 (canonical: file_edit, test_run, build, commit, pr, config_change, \
                 dependency_change, schema_migration, user_correction, explicit_intent)"
            ),
        }
    }
    CaptureFastPathPolicy {
        min_files_changed,
        min_tool_calls,
        require_completed: cfg.require_completed,
        signals,
    }
}

fn resolve_keywords(raw: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut keywords = Vec::new();
    let mut truncated = 0usize;
    for value in raw {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if value.chars().count() > limits::KEYWORD_CHARS {
            truncated += 1;
            continue;
        }
        let key = value.to_lowercase();
        if seen.insert(key) {
            if keywords.len() >= limits::KEYWORDS {
                tracing::warn!(
                    "memory.capture.keywords: keeping the first {} entries; the rest are dropped",
                    limits::KEYWORDS
                );
                break;
            }
            keywords.push(value.to_string());
        }
    }
    if truncated > 0 {
        tracing::warn!(
            "memory.capture.keywords: {truncated} keyword(s) longer than {} chars dropped",
            limits::KEYWORD_CHARS
        );
    }
    keywords
}

fn bounded_policy_version(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        tracing::warn!("memory.capture.policy_version is empty; using {DEFAULT_POLICY_VERSION:?}");
        return DEFAULT_POLICY_VERSION.to_string();
    }
    if raw.chars().count() > limits::POLICY_VERSION_CHARS {
        tracing::warn!(
            "memory.capture.policy_version is longer than {} chars; truncating",
            limits::POLICY_VERSION_CHARS
        );
        return raw.chars().take(limits::POLICY_VERSION_CHARS).collect();
    }
    raw.to_string()
}

fn clamp_usize(value: usize, min: usize, max: usize, default: usize, field: &str) -> usize {
    if value == 0 {
        tracing::warn!("{field}=0 is invalid; using the default {default}");
        return default;
    }
    if value < min {
        tracing::warn!("{field}={value} is below the minimum {min}; clamping");
        return min;
    }
    if value > max {
        tracing::warn!("{field}={value} is above the maximum {max}; clamping");
        return max;
    }
    value
}

fn clamp_u32(value: u32, min: u32, max: u32, default: u32, field: &str) -> u32 {
    if value == 0 && min > 0 {
        tracing::warn!("{field}=0 is invalid; using the default {default}");
        return default;
    }
    if value < min {
        tracing::warn!("{field}={value} is below the minimum {min}; clamping");
        return min;
    }
    if value > max {
        tracing::warn!("{field}={value} is above the maximum {max}; clamping");
        return max;
    }
    value
}

fn clamp_u64(value: u64, min: u64, max: u64, default: u64, field: &str) -> u64 {
    if value == 0 {
        tracing::warn!("{field}=0 is invalid; using the default {default}");
        return default;
    }
    if value < min {
        tracing::warn!("{field}={value} is below the minimum {min}; clamping");
        return min;
    }
    if value > max {
        tracing::warn!("{field}={value} is above the maximum {max}; clamping");
        return max;
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_with(mode: &str) -> CapturePolicy {
        CapturePolicy::from_config(&MemoryCaptureConfig {
            mode: mode.to_string(),
            ..Default::default()
        })
    }

    #[test]
    fn default_policy_is_hybrid_and_matches_the_contract() {
        let policy = CapturePolicy::default();
        assert_eq!(policy.mode, CaptureMode::Hybrid);
        assert!(policy.enabled());
        assert_eq!(policy.max_delta_chars, 16_000);
        assert_eq!(policy.max_turns, 12);
        assert_eq!(policy.retention_days, 14);
        assert!(policy.redact);
        assert_eq!(policy.policy_version, DEFAULT_POLICY_VERSION);
        assert_eq!(policy.fast_path.min_files_changed, 1);
        assert_eq!(policy.fast_path.min_tool_calls, 2);
        assert!(policy.fast_path.require_completed);
        assert_eq!(policy.fast_path.signals.len(), 10);
        assert!(policy.keywords.contains(&"ricorda".to_string()));
        assert!(policy.keywords.contains(&"from now on".to_string()));
    }

    #[test]
    fn mode_resolution_is_case_insensitive_and_unknown_is_off() {
        assert_eq!(CaptureMode::resolve("OFF"), CaptureMode::Off);
        assert_eq!(CaptureMode::resolve(" full "), CaptureMode::Full);
        assert_eq!(CaptureMode::resolve("Hybrid"), CaptureMode::Hybrid);
        assert_eq!(CaptureMode::resolve("signals"), CaptureMode::Signals);
        assert_eq!(CaptureMode::resolve("banana"), CaptureMode::Off);
        assert_eq!(CaptureMode::resolve(""), CaptureMode::Off);
        assert_eq!(CaptureMode::default(), CaptureMode::Off);
    }

    #[test]
    fn mode_predicates_match_the_spec() {
        assert!(!CaptureMode::Off.is_enabled());
        assert!(CaptureMode::Full.captures_every_stop());
        assert!(CaptureMode::Hybrid.captures_every_stop());
        assert!(!CaptureMode::Signals.captures_every_stop());
        assert!(CaptureMode::Signals.signals_gate());
        assert!(!CaptureMode::Hybrid.signals_gate());
    }

    #[test]
    fn caps_are_clamped_with_defaults() {
        let policy = CapturePolicy::from_config(&MemoryCaptureConfig {
            max_delta_chars: 1,
            max_turns: 0,
            retention_days: 0,
            policy_version: "   ".to_string(),
            ..Default::default()
        });
        assert_eq!(policy.max_delta_chars, limits::MAX_DELTA_CHARS.0);
        assert_eq!(policy.max_turns, 12);
        assert_eq!(policy.retention_days, 14);
        assert_eq!(policy.policy_version, DEFAULT_POLICY_VERSION);

        let policy = CapturePolicy::from_config(&MemoryCaptureConfig {
            max_delta_chars: usize::MAX,
            max_turns: u32::MAX,
            retention_days: u64::MAX,
            policy_version: "x".repeat(100),
            ..Default::default()
        });
        assert_eq!(policy.max_delta_chars, limits::MAX_DELTA_CHARS.1);
        assert_eq!(policy.max_turns, limits::MAX_TURNS.1);
        assert_eq!(policy.retention_days, limits::RETENTION_DAYS.1);
        assert_eq!(policy.policy_version.chars().count(), 64);
    }

    #[test]
    fn file_create_and_delete_map_to_the_file_edit_arm() {
        assert_eq!(
            CaptureSignal::resolve("file_create"),
            Some(CaptureSignal::FileEdit)
        );
        assert_eq!(
            CaptureSignal::resolve("file_delete"),
            Some(CaptureSignal::FileEdit)
        );
    }

    #[test]
    fn decision_labels_are_stable() {
        assert_eq!(CaptureDecision::Skip.as_str(), "skip");
        assert_eq!(CaptureDecision::FastPath.as_str(), "fast");
        assert_eq!(CaptureDecision::Queued.as_str(), "queued");
        assert!(!CaptureDecision::Skip.captures());
        assert!(CaptureDecision::FastPath.captures());
        assert!(CaptureDecision::Queued.captures());
    }

    #[test]
    fn signals_are_canonicalized_deduped_and_unknowns_dropped() {
        let policy = CapturePolicy::from_config(&MemoryCaptureConfig {
            fast_path: MemoryCaptureFastPathConfig {
                signals: vec![
                    "file_edit".to_string(),
                    "FILE-EDIT".to_string(),
                    "test".to_string(),
                    "pull_request".to_string(),
                    "bogus".to_string(),
                ],
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            policy.fast_path.signals,
            vec![
                CaptureSignal::FileEdit,
                CaptureSignal::TestRun,
                CaptureSignal::Pr
            ]
        );
    }

    #[test]
    fn keywords_are_trimmed_deduped_and_bounded() {
        let policy = CapturePolicy::from_config(&MemoryCaptureConfig {
            keywords: vec![
                " remember ".to_string(),
                "REMEMBER".to_string(),
                "".to_string(),
                "x".repeat(65),
                "ricorda".to_string(),
            ],
            ..Default::default()
        });
        assert_eq!(
            policy.keywords,
            vec!["remember".to_string(), "ricorda".to_string()]
        );
    }

    #[test]
    fn fast_path_thresholds_are_or_arms() {
        let policy = policy_with("hybrid");
        let evidence = CaptureEvidence {
            files_changed: 1,
            tool_calls: 0,
            completed: true,
            signals: &[],
        };
        assert!(policy.fast_path_matches(&evidence));

        let evidence = CaptureEvidence {
            files_changed: 0,
            tool_calls: 2,
            completed: true,
            signals: &[],
        };
        assert!(policy.fast_path_matches(&evidence));

        let evidence = CaptureEvidence {
            files_changed: 0,
            tool_calls: 0,
            completed: true,
            signals: &[CaptureSignal::Commit],
        };
        assert!(policy.fast_path_matches(&evidence));

        let evidence = CaptureEvidence {
            files_changed: 0,
            tool_calls: 0,
            completed: true,
            signals: &[CaptureSignal::Build],
        };
        assert!(policy.fast_path_matches(&evidence));
    }

    #[test]
    fn require_completed_blocks_only_the_fast_path() {
        let policy = policy_with("hybrid");
        let evidence = CaptureEvidence {
            files_changed: 10,
            tool_calls: 10,
            completed: false,
            signals: &[CaptureSignal::Commit],
        };
        assert!(!policy.fast_path_matches(&evidence));
        assert_eq!(policy.decide(&evidence), CaptureDecision::Queued);

        let policy = CapturePolicy::from_config(&MemoryCaptureConfig {
            mode: "hybrid".to_string(),
            fast_path: MemoryCaptureFastPathConfig {
                require_completed: false,
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(policy.decide(&evidence), CaptureDecision::FastPath);
    }

    #[test]
    fn zero_thresholds_disable_the_count_arms() {
        let policy = CapturePolicy::from_config(&MemoryCaptureConfig {
            mode: "hybrid".to_string(),
            fast_path: MemoryCaptureFastPathConfig {
                min_files_changed: 0,
                min_tool_calls: 0,
                signals: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        });
        let evidence = CaptureEvidence {
            files_changed: 100,
            tool_calls: 100,
            completed: true,
            signals: &[CaptureSignal::Commit],
        };
        assert!(!policy.fast_path_matches(&evidence));
    }

    #[test]
    fn decision_matrix_matches_the_spec() {
        let empty = CaptureEvidence::default();
        let hit = CaptureEvidence {
            files_changed: 1,
            ..Default::default()
        };

        assert_eq!(policy_with("off").decide(&hit), CaptureDecision::Skip);
        assert_eq!(
            policy_with("full").decide(&empty),
            CaptureDecision::FastPath
        );
        assert_eq!(
            policy_with("hybrid").decide(&empty),
            CaptureDecision::Queued
        );
        assert_eq!(
            policy_with("hybrid").decide(&hit),
            CaptureDecision::FastPath
        );
        assert_eq!(policy_with("signals").decide(&empty), CaptureDecision::Skip);
        assert_eq!(
            policy_with("signals").decide(&hit),
            CaptureDecision::FastPath
        );
    }
}
