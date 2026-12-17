//! WQ-14 T1.5 - the advice rule table (spec section 8.5).
//!
//! Rules are data: every threshold, cooldown, budget, severity, scope, action
//! and message lives in [`RULES`]. The evaluator never hard-codes a policy
//! value; config only overrides a rule through
//! `health.advice.rules.<id>.*` ([`HealthAdviceRuleOverride`]).
//!
//! Messages are templates over closed metric names and the known `{project}`
//! label. [`render_message`] formats them; an unknown placeholder is left
//! untouched and a missing metric renders as `n/a`, so a message can never
//! smuggle query text, memory content or a path.

use std::collections::BTreeMap;

use ibis_core::config::HealthAdviceConfig;
use ibis_core::health::{
    AdviceRuleId, HealthActionKind, HealthAdviceMode, HealthScope, MetricName, MetricUnit, Severity,
};

/// Comparison used by a trigger threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThresholdOp {
    /// Strictly greater than the threshold.
    Gt,
    /// Greater than or equal to the threshold.
    Gte,
}

/// A companion sample-size gate: the rule is only meaningful when this metric
/// is at least `value` (e.g. `ai.calls.count >= 100`). The metric is also
/// persisted in the evidence so the user sees the sample size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MinSamples {
    pub metric: MetricName,
    pub value: f64,
}

/// One trigger or clear threshold.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Threshold {
    pub metric: MetricName,
    pub op: ThresholdOp,
    pub value: f64,
    /// Optional sample-size gate.
    pub min_samples: Option<MinSamples>,
}

impl Threshold {
    /// Whether the observed value crosses the trigger. A missing value or a
    /// missing/insufficient sample size never triggers.
    pub fn triggered(&self, value: f64, min_value: Option<f64>) -> bool {
        let above = match self.op {
            ThresholdOp::Gt => value > self.value,
            ThresholdOp::Gte => value >= self.value,
        };
        above
            && match self.min_samples {
                Some(min) => min_value.map(|sample| sample >= min.value).unwrap_or(false),
                None => true,
            }
    }

    /// Whether the observed value is below the clear threshold. A missing
    /// sample size clears (no traffic means no active condition); a missing
    /// value with a satisfied sample size does not clear (conservative).
    pub fn cleared(&self, value: Option<f64>, min_value: Option<f64>) -> bool {
        if let Some(min) = self.min_samples {
            if min_value.map(|sample| sample < min.value).unwrap_or(true) {
                return true;
            }
        }
        value.map(|value| value < self.value).unwrap_or(false)
    }
}

/// Static action metadata attached to a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleAction {
    pub kind: HealthActionKind,
    pub tool: Option<&'static str>,
    pub command: Option<&'static str>,
    pub args: &'static [(&'static str, &'static str)],
}

/// One advice rule. All fields are policy data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdviceRule {
    pub id: AdviceRuleId,
    pub severity: Severity,
    pub scope: HealthScope,
    /// OR semantics: any triggered threshold opens the advice.
    pub trigger: &'static [Threshold],
    /// AND semantics: every threshold must be below its clear value.
    pub clear: &'static [Threshold],
    /// Consecutive trigger evaluations required before opening.
    pub window: u32,
    /// Consecutive clear evaluations required before closing.
    pub clear_window: u32,
    /// Minimum time between two advice rows for the same key.
    pub cooldown_secs: u64,
    /// Maximum advice rows for this rule in a rolling 24 h.
    pub max_per_day: u32,
    /// Whether the action is in the `auto_safe` whitelist (spec section 9.1).
    pub auto_safe: bool,
    /// Open advice expires after this long without a re-evaluation.
    pub expire_after_secs: u64,
    pub action: RuleAction,
    /// Template over `{metric.name}` placeholders and `{project}`.
    pub message: &'static str,
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB: f64 = 1024.0 * 1024.0;
const DAY: u64 = 86_400;

/// The 11 shipped rules (spec section 8.5). The order is stable: it is the
/// evaluation order and the order used by docs/evidence.
pub static RULES: &[AdviceRule] = &[
    AdviceRule {
        id: AdviceRuleId::StorageGrowth,
        severity: Severity::Warn,
        scope: HealthScope::Global,
        trigger: &[
            Threshold {
                metric: MetricName::StorageDbBytes,
                op: ThresholdOp::Gt,
                value: 5.0 * GIB,
                min_samples: None,
            },
            Threshold {
                metric: MetricName::StorageDbGrowth7dRatio,
                op: ThresholdOp::Gt,
                value: 0.20,
                min_samples: None,
            },
        ],
        clear: &[
            Threshold {
                metric: MetricName::StorageDbBytes,
                op: ThresholdOp::Gt,
                value: 4.0 * GIB,
                min_samples: None,
            },
            Threshold {
                metric: MetricName::StorageDbGrowth7dRatio,
                op: ThresholdOp::Gt,
                value: 0.10,
                min_samples: None,
            },
        ],
        window: 1,
        clear_window: 2,
        cooldown_secs: DAY,
        max_per_day: 1,
        auto_safe: true,
        expire_after_secs: 7 * DAY,
        action: RuleAction {
            kind: HealthActionKind::PruneExpiredCaches,
            tool: None,
            command: None,
            args: &[],
        },
        message: "storage growth: db {storage.db.bytes} bytes, 7d {storage.db.growth_7d.ratio}",
    },
    AdviceRule {
        id: AdviceRuleId::ReviewBacklog,
        severity: Severity::Warn,
        scope: HealthScope::Global,
        trigger: &[
            Threshold {
                metric: MetricName::MemoryPendingReviewCount,
                op: ThresholdOp::Gt,
                value: 50.0,
                min_samples: None,
            },
            Threshold {
                metric: MetricName::MemoryPendingReviewOldestDays,
                op: ThresholdOp::Gt,
                value: 14.0,
                min_samples: None,
            },
        ],
        clear: &[
            Threshold {
                metric: MetricName::MemoryPendingReviewCount,
                op: ThresholdOp::Gt,
                value: 40.0,
                min_samples: None,
            },
            Threshold {
                metric: MetricName::MemoryPendingReviewOldestDays,
                op: ThresholdOp::Gt,
                value: 10.0,
                min_samples: None,
            },
        ],
        window: 1,
        clear_window: 2,
        cooldown_secs: DAY,
        max_per_day: 1,
        auto_safe: false,
        expire_after_secs: 7 * DAY,
        action: RuleAction {
            kind: HealthActionKind::Manual,
            tool: Some("memory_review"),
            command: None,
            args: &[("action", "list")],
        },
        message: "review backlog: {memory.pending_review.count} pending, oldest {memory.pending_review.oldest_days}d",
    },
    AdviceRule {
        id: AdviceRuleId::CaptureNoise,
        severity: Severity::Warn,
        scope: HealthScope::Global,
        trigger: &[Threshold {
            metric: MetricName::EfficacyCaptureRejectRatio,
            op: ThresholdOp::Gt,
            value: 0.50,
            min_samples: Some(MinSamples {
                metric: MetricName::EfficacyCaptureReviewCount,
                value: 50.0,
            }),
        }],
        clear: &[Threshold {
            metric: MetricName::EfficacyCaptureRejectRatio,
            op: ThresholdOp::Gt,
            value: 0.35,
            min_samples: Some(MinSamples {
                metric: MetricName::EfficacyCaptureReviewCount,
                value: 50.0,
            }),
        }],
        window: 2,
        clear_window: 2,
        cooldown_secs: DAY,
        max_per_day: 1,
        auto_safe: false,
        expire_after_secs: 7 * DAY,
        action: RuleAction {
            kind: HealthActionKind::Manual,
            tool: Some("memory_review"),
            command: None,
            args: &[("action", "list")],
        },
        message: "capture noise: reject ratio {efficacy.capture.reject_ratio} over {efficacy.capture.review_count} reviews",
    },
    AdviceRule {
        id: AdviceRuleId::DeadMemory,
        severity: Severity::Info,
        scope: HealthScope::Global,
        trigger: &[Threshold {
            metric: MetricName::EfficacyNeverAccessed90dRatio,
            op: ThresholdOp::Gt,
            value: 0.40,
            min_samples: None,
        }],
        clear: &[Threshold {
            metric: MetricName::EfficacyNeverAccessed90dRatio,
            op: ThresholdOp::Gt,
            value: 0.30,
            min_samples: None,
        }],
        window: 2,
        clear_window: 2,
        cooldown_secs: DAY,
        max_per_day: 1,
        auto_safe: false,
        expire_after_secs: 14 * DAY,
        action: RuleAction {
            kind: HealthActionKind::Manual,
            tool: Some("memory_consolidate"),
            command: None,
            args: &[],
        },
        message: "dead memory: {efficacy.never_accessed_90d.ratio} never accessed in 90d",
    },
    AdviceRule {
        id: AdviceRuleId::StaleIndex,
        severity: Severity::Warn,
        scope: HealthScope::Project,
        trigger: &[
            Threshold {
                metric: MetricName::GitIngestLagCommits,
                op: ThresholdOp::Gt,
                value: 20.0,
                min_samples: None,
            },
            Threshold {
                metric: MetricName::GitIngestLagHours,
                op: ThresholdOp::Gt,
                value: 168.0,
                min_samples: None,
            },
        ],
        clear: &[
            Threshold {
                metric: MetricName::GitIngestLagCommits,
                op: ThresholdOp::Gt,
                value: 10.0,
                min_samples: None,
            },
            Threshold {
                metric: MetricName::GitIngestLagHours,
                op: ThresholdOp::Gt,
                value: 96.0,
                min_samples: None,
            },
        ],
        window: 1,
        clear_window: 2,
        cooldown_secs: 6 * 3_600,
        max_per_day: 3,
        auto_safe: true,
        expire_after_secs: 3 * DAY,
        action: RuleAction {
            kind: HealthActionKind::IncrementalIngest,
            tool: None,
            command: None,
            args: &[("max_repos", "1")],
        },
        message: "{project}: {git.ingest_lag_commits} commits behind, {git.ingest_lag_hours}h",
    },
    AdviceRule {
        id: AdviceRuleId::IngestFailure,
        severity: Severity::Error,
        scope: HealthScope::Global,
        trigger: &[Threshold {
            metric: MetricName::RuntimeIngestFailures24h,
            op: ThresholdOp::Gte,
            value: 3.0,
            min_samples: None,
        }],
        clear: &[Threshold {
            metric: MetricName::RuntimeIngestFailures24h,
            op: ThresholdOp::Gte,
            value: 1.0,
            min_samples: None,
        }],
        window: 1,
        clear_window: 2,
        cooldown_secs: 3_600,
        max_per_day: 6,
        auto_safe: false,
        expire_after_secs: 2 * DAY,
        action: RuleAction {
            kind: HealthActionKind::Manual,
            tool: Some("analyze_logs"),
            command: None,
            args: &[],
        },
        message: "ingest failures: {runtime.ingest.failures_24h} in 24h",
    },
    AdviceRule {
        id: AdviceRuleId::AiDegraded,
        severity: Severity::Error,
        scope: HealthScope::Global,
        trigger: &[
            Threshold {
                metric: MetricName::AiErrorsRatio,
                op: ThresholdOp::Gt,
                value: 0.10,
                min_samples: Some(MinSamples {
                    metric: MetricName::AiCallsCount,
                    value: 100.0,
                }),
            },
            Threshold {
                metric: MetricName::AiLatencyP95Ms,
                op: ThresholdOp::Gt,
                value: 30_000.0,
                min_samples: Some(MinSamples {
                    metric: MetricName::AiCallsCount,
                    value: 100.0,
                }),
            },
        ],
        clear: &[
            Threshold {
                metric: MetricName::AiErrorsRatio,
                op: ThresholdOp::Gt,
                value: 0.05,
                min_samples: Some(MinSamples {
                    metric: MetricName::AiCallsCount,
                    value: 100.0,
                }),
            },
            Threshold {
                metric: MetricName::AiLatencyP95Ms,
                op: ThresholdOp::Gt,
                value: 20_000.0,
                min_samples: Some(MinSamples {
                    metric: MetricName::AiCallsCount,
                    value: 100.0,
                }),
            },
        ],
        window: 2,
        clear_window: 2,
        cooldown_secs: 1_800,
        max_per_day: 8,
        auto_safe: false,
        expire_after_secs: 2 * DAY,
        action: RuleAction {
            kind: HealthActionKind::Manual,
            tool: Some("settings_get"),
            command: None,
            args: &[],
        },
        message: "AI degraded: error ratio {ai.errors.ratio}, p95 {ai.latency.p95_ms}ms",
    },
    AdviceRule {
        id: AdviceRuleId::TaskStuck,
        severity: Severity::Error,
        scope: HealthScope::Global,
        trigger: &[Threshold {
            metric: MetricName::RuntimeTasksOldestQueuedSecs,
            op: ThresholdOp::Gt,
            value: 1_800.0,
            min_samples: None,
        }],
        clear: &[Threshold {
            metric: MetricName::RuntimeTasksOldestQueuedSecs,
            op: ThresholdOp::Gt,
            value: 900.0,
            min_samples: None,
        }],
        window: 1,
        clear_window: 2,
        cooldown_secs: 1_800,
        max_per_day: 6,
        auto_safe: true,
        expire_after_secs: 2 * DAY,
        action: RuleAction {
            kind: HealthActionKind::RequeueExpiredTasks,
            tool: None,
            command: None,
            args: &[("mode", "requeue")],
        },
        message: "task stuck: oldest queued {runtime.tasks.oldest_queued_secs}s",
    },
    AdviceRule {
        id: AdviceRuleId::DbLatency,
        severity: Severity::Warn,
        scope: HealthScope::Global,
        trigger: &[Threshold {
            metric: MetricName::RuntimeDbLatencyMs,
            op: ThresholdOp::Gt,
            value: 250.0,
            min_samples: None,
        }],
        clear: &[Threshold {
            metric: MetricName::RuntimeDbLatencyMs,
            op: ThresholdOp::Gt,
            value: 150.0,
            min_samples: None,
        }],
        window: 2,
        clear_window: 2,
        cooldown_secs: 3_600,
        max_per_day: 3,
        auto_safe: false,
        expire_after_secs: 2 * DAY,
        action: RuleAction {
            kind: HealthActionKind::Manual,
            tool: Some("system_status"),
            command: None,
            args: &[("section", "runtime")],
        },
        message: "db latency: {runtime.db.latency_ms}ms",
    },
    AdviceRule {
        id: AdviceRuleId::LogUnbounded,
        severity: Severity::Info,
        scope: HealthScope::Global,
        trigger: &[Threshold {
            metric: MetricName::StorageLogBytes,
            op: ThresholdOp::Gt,
            value: 100.0 * MIB,
            min_samples: None,
        }],
        clear: &[Threshold {
            metric: MetricName::StorageLogBytes,
            op: ThresholdOp::Gt,
            value: 80.0 * MIB,
            min_samples: None,
        }],
        window: 1,
        clear_window: 2,
        cooldown_secs: DAY,
        max_per_day: 1,
        auto_safe: false,
        expire_after_secs: 7 * DAY,
        action: RuleAction {
            kind: HealthActionKind::Manual,
            tool: Some("settings_open_ui"),
            command: None,
            args: &[],
        },
        message: "log unbounded: {storage.log.bytes} bytes",
    },
    AdviceRule {
        id: AdviceRuleId::DynamicsShadowStale,
        severity: Severity::Info,
        scope: HealthScope::Global,
        trigger: &[Threshold {
            metric: MetricName::DynamicsShadowAgeDays,
            op: ThresholdOp::Gt,
            value: 14.0,
            min_samples: Some(MinSamples {
                metric: MetricName::DynamicsShadowEvents,
                value: 100.0,
            }),
        }],
        clear: &[Threshold {
            metric: MetricName::DynamicsShadowAgeDays,
            op: ThresholdOp::Gt,
            value: 7.0,
            min_samples: Some(MinSamples {
                metric: MetricName::DynamicsShadowEvents,
                value: 100.0,
            }),
        }],
        window: 1,
        clear_window: 2,
        cooldown_secs: 7 * DAY,
        max_per_day: 1,
        auto_safe: false,
        expire_after_secs: 14 * DAY,
        action: RuleAction {
            kind: HealthActionKind::Manual,
            tool: None,
            command: Some("ibis dynamics report"),
            args: &[("since", "14d")],
        },
        message: "dynamics shadow stale: {dynamics.shadow.age_days}d, {dynamics.shadow.events} events",
    },
];

/// A rule with config overrides applied. The evaluator consumes this shape.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRule {
    pub rule: &'static AdviceRule,
    pub trigger: Vec<Threshold>,
    pub clear: Vec<Threshold>,
    pub cooldown_secs: u64,
    pub max_per_day: u32,
    pub mode: HealthAdviceMode,
    pub enabled: bool,
}

/// Applies `health.advice.rules.<id>.*` to the static table. The single
/// `trigger`/`clear` override applies to the first (primary) threshold of the
/// rule; the global `cooldown_secs` is the fallback only for a rule that sets
/// zero (none shipped), and the global `max_per_day` is the cap when no
/// per-rule override is present.
pub fn resolve(advice: &HealthAdviceConfig) -> Vec<ResolvedRule> {
    let (global_mode, _) = advice.resolved_mode();
    RULES
        .iter()
        .map(|rule| {
            let over = advice.rules.get(rule.id.as_str());
            let mut trigger = rule.trigger.to_vec();
            let mut clear = rule.clear.to_vec();
            if let Some(value) = over.and_then(|over| over.trigger) {
                if let Some(first) = trigger.first_mut() {
                    first.value = value;
                }
            }
            if let Some(value) = over.and_then(|over| over.clear) {
                if let Some(first) = clear.first_mut() {
                    first.value = value;
                }
            }
            let default_cooldown = if rule.cooldown_secs == 0 {
                advice.cooldown_secs
            } else {
                rule.cooldown_secs
            };
            let cooldown_secs = over
                .and_then(|over| over.cooldown_secs)
                .unwrap_or(default_cooldown)
                .clamp(60, 86_400);
            let max_per_day = over
                .and_then(|over| over.max_per_day)
                .unwrap_or(rule.max_per_day.min(advice.max_per_day.max(1)))
                .clamp(1, 1_000);
            let mode = over
                .and_then(|over| over.mode.as_deref())
                .and_then(HealthAdviceMode::parse)
                .unwrap_or(global_mode);
            let enabled = over.and_then(|over| over.enabled).unwrap_or(true);
            ResolvedRule {
                rule,
                trigger,
                clear,
                cooldown_secs,
                max_per_day,
                mode,
                enabled,
            }
        })
        .collect()
}

/// Renders a rule message from closed metric evidence and the known project
/// label. Missing metrics render as `n/a`; unknown placeholders are left
/// verbatim (the unit test forbids them in the shipped table).
pub fn render_message(
    template: &str,
    evidence: &BTreeMap<MetricName, f64>,
    project: Option<&str>,
) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &rest[start + 1..start + end];
        if name == "project" {
            out.push_str(project.unwrap_or("global"));
        } else if let Some(metric) = MetricName::parse(name) {
            match evidence.get(&metric) {
                Some(value) => out.push_str(&format_value(metric.unit(), *value)),
                None => out.push_str("n/a"),
            }
        } else {
            out.push('{');
            out.push_str(name);
            out.push('}');
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// Content-free number formatting by the metric's closed unit.
pub fn format_value(unit: MetricUnit, value: f64) -> String {
    match unit {
        MetricUnit::Ratio => format!("{value:.2}"),
        MetricUnit::Usd => format!("{value:.2}"),
        MetricUnit::Bytes | MetricUnit::Count => {
            if value.fract().abs() < f64::EPSILON {
                format!("{value:.0}")
            } else {
                format!("{value:.1}")
            }
        }
        MetricUnit::Ms | MetricUnit::Seconds | MetricUnit::Days | MetricUnit::Hours => {
            if value.fract().abs() < f64::EPSILON {
                format!("{value:.0}")
            } else {
                format!("{value:.1}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_has_all_eleven_rules_with_data() {
        assert_eq!(RULES.len(), 11);
        let mut seen = std::collections::BTreeSet::new();
        for rule in RULES {
            assert!(seen.insert(rule.id.as_str()), "duplicate {}", rule.id);
            assert!(!rule.trigger.is_empty(), "{} has no trigger", rule.id);
            assert!(!rule.clear.is_empty(), "{} has no clear", rule.id);
            assert!(rule.window >= 1, "{} window", rule.id);
            assert!(rule.clear_window >= 1, "{} clear window", rule.id);
            assert!(rule.cooldown_secs >= 60, "{} cooldown", rule.id);
            assert!(rule.max_per_day >= 1, "{} max/day", rule.id);
            assert!(rule.expire_after_secs > 0, "{} expiry", rule.id);
            assert!(!rule.message.is_empty(), "{} message", rule.id);
            if rule.auto_safe {
                assert!(
                    rule.action.kind.is_auto_safe(),
                    "{} auto_safe action is not whitelisted",
                    rule.id
                );
            } else {
                assert_eq!(
                    rule.action.kind,
                    HealthActionKind::Manual,
                    "{} non-auto rule must be manual",
                    rule.id
                );
            }
        }
        for id in AdviceRuleId::ALL {
            assert!(seen.contains(id.as_str()), "missing rule {id}");
        }
    }

    #[test]
    fn messages_use_only_closed_placeholders() {
        let evidence: BTreeMap<MetricName, f64> = MetricName::ALL
            .iter()
            .map(|metric| (*metric, 1.0))
            .collect();
        for rule in RULES {
            let rendered = render_message(rule.message, &evidence, Some("ibis-assistant"));
            assert!(!rendered.contains('{'), "{}: {rendered}", rule.id);
            assert!(!rendered.contains('}'), "{}: {rendered}", rule.id);
            assert!(
                !rendered.to_ascii_lowercase().contains("query"),
                "{}: {rendered}",
                rule.id
            );
        }
    }

    #[test]
    fn message_renders_numbers_and_project_without_free_text() {
        let mut evidence = BTreeMap::new();
        evidence.insert(MetricName::MemoryPendingReviewCount, 63.0);
        evidence.insert(MetricName::MemoryPendingReviewOldestDays, 21.0);
        let rule = RULES
            .iter()
            .find(|rule| rule.id == AdviceRuleId::ReviewBacklog)
            .expect("review rule");
        let rendered = render_message(rule.message, &evidence, None);
        assert_eq!(rendered, "review backlog: 63 pending, oldest 21d");
        let stale = RULES
            .iter()
            .find(|rule| rule.id == AdviceRuleId::StaleIndex)
            .expect("stale rule");
        let mut evidence = BTreeMap::new();
        evidence.insert(MetricName::GitIngestLagCommits, 38.0);
        evidence.insert(MetricName::GitIngestLagHours, 30.0);
        assert_eq!(
            render_message(stale.message, &evidence, Some("ibis-assistant")),
            "ibis-assistant: 38 commits behind, 30h"
        );
        // A missing metric is a known placeholder, never an error.
        assert_eq!(
            render_message("ratio {ai.errors.ratio}", &BTreeMap::new(), None),
            "ratio n/a"
        );
    }

    #[test]
    fn resolve_applies_overrides_and_global_caps() {
        let mut advice = HealthAdviceConfig::default();
        advice.rules.insert(
            "review_backlog".to_string(),
            ibis_core::config::HealthAdviceRuleOverride {
                enabled: Some(false),
                trigger: Some(10.0),
                clear: Some(5.0),
                cooldown_secs: Some(120),
                max_per_day: Some(2),
                mode: Some("advise".to_string()),
            },
        );
        advice.max_per_day = 5;
        let rules = resolve(&advice);
        let review = rules
            .iter()
            .find(|rule| rule.rule.id == AdviceRuleId::ReviewBacklog)
            .expect("review");
        assert!(!review.enabled);
        assert_eq!(review.trigger[0].value, 10.0);
        assert_eq!(review.clear[0].value, 5.0);
        assert_eq!(review.cooldown_secs, 120);
        assert_eq!(review.max_per_day, 2);
        assert_eq!(review.mode, HealthAdviceMode::Advise);
        // A rule without an override is capped by the global max/day.
        let storage = rules
            .iter()
            .find(|rule| rule.rule.id == AdviceRuleId::StorageGrowth)
            .expect("storage");
        assert_eq!(storage.max_per_day, 1);
        assert_eq!(storage.mode, HealthAdviceMode::AutoSafe);
    }

    #[test]
    fn threshold_trigger_and_clear_respect_the_sample_gate() {
        let threshold = Threshold {
            metric: MetricName::AiErrorsRatio,
            op: ThresholdOp::Gt,
            value: 0.10,
            min_samples: Some(MinSamples {
                metric: MetricName::AiCallsCount,
                value: 100.0,
            }),
        };
        assert!(!threshold.triggered(0.20, Some(99.0)));
        assert!(threshold.triggered(0.20, Some(100.0)));
        assert!(!threshold.triggered(0.10, Some(100.0)));
        assert!(threshold.cleared(Some(0.05), Some(100.0)));
        assert!(!threshold.cleared(Some(0.20), Some(100.0)));
        // No traffic clears; no value with traffic does not.
        assert!(threshold.cleared(Some(0.20), Some(10.0)));
        assert!(!threshold.cleared(None, Some(100.0)));
    }

    #[test]
    fn value_formatting_is_unit_aware_and_content_free() {
        assert_eq!(format_value(MetricUnit::Count, 63.0), "63");
        assert_eq!(format_value(MetricUnit::Ratio, 0.1234), "0.12");
        assert_eq!(format_value(MetricUnit::Bytes, 5368709120.0), "5368709120");
        assert_eq!(format_value(MetricUnit::Days, 14.5), "14.5");
        assert_eq!(format_value(MetricUnit::Ms, 30000.0), "30000");
    }
}
