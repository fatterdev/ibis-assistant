//! WQ-14 T1.4/T1.5 - `ibis://health` update notifications.
//!
//! The collector calls [`publish`] after a committed snapshot and advice
//! evaluation. Fires are deliberately sparse (WQ-14 spec §10.2/§12):
//! - only a new `warn`/`error` advice, a status change or an advice lifecycle
//!   change (the caller passes `dedupe_key:status` signatures);
//! - at most one fire per 60 s per scope, with coalescing;
//! - `info` advice never fires;
//! - no subscribers is a no-op (the 60 s budget is not consumed).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use ibis_core::health::{HealthScope, HealthStatus};
use ibis_db::executor::Executor;

use crate::resources::ResourceSubscriptions;

/// Per-scope notification rate limit (spec §10.2).
pub const HEALTH_NOTIFY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct ScopeState {
    last_status: Option<HealthStatus>,
    last_advice: BTreeSet<String>,
    last_fired: Option<Instant>,
    pending: bool,
}

/// Coalescing gate for the health resource notifications.
#[derive(Default)]
pub struct HealthNotifier {
    scopes: HashMap<String, ScopeState>,
}

impl HealthNotifier {
    /// Records the current status/advice signature and returns whether a
    /// notification should fire now. The signatures are
    /// `dedupe_key:status`, so a lifecycle transition is a change too. A
    /// change inside the 60 s window is kept pending and fires on the first
    /// observation after the window.
    pub fn should_fire(
        &mut self,
        scope: &str,
        status: HealthStatus,
        advice_keys: &[String],
        now: Instant,
    ) -> bool {
        let state = self.scopes.entry(scope.to_string()).or_default();
        let keys: BTreeSet<String> = advice_keys.iter().cloned().collect();
        let status_changed = state.last_status != Some(status);
        let new_advice = keys.iter().any(|key| !state.last_advice.contains(key));
        let advice_changed = state.last_advice.iter().any(|key| !keys.contains(key));
        state.last_status = Some(status);
        state.last_advice = keys;
        if status_changed || new_advice || advice_changed {
            state.pending = true;
        }
        if !state.pending {
            return false;
        }
        let allowed = state
            .last_fired
            .map(|fired| now.duration_since(fired) >= HEALTH_NOTIFY_INTERVAL)
            .unwrap_or(true);
        if allowed {
            state.last_fired = Some(now);
            state.pending = false;
            true
        } else {
            false
        }
    }
}

/// Publishes the health resource updates after a committed snapshot. Reads
/// open `warn`/`error` advice once, groups it by scope and fires only scopes
/// with subscribers.
pub async fn publish(
    subscriptions: &ResourceSubscriptions,
    db: &dyn Executor,
    status: HealthStatus,
    notifier: &mut HealthNotifier,
) {
    if !subscriptions.has_subscribers_with_prefix(ibis_search::health::HEALTH_URI) {
        return;
    }
    let advice = match ibis_search::health::all_advice(db, false, 200).await {
        Ok(advice) => advice,
        Err(error) => {
            tracing::debug!(
                "[HEALTH] notification advice read failed: {}",
                crate::health::safe_error(&error)
            );
            return;
        }
    };
    let global_keys: Vec<String> = advice
        .iter()
        .filter(|item| item.scope == HealthScope::Global)
        .map(|item| format!("{}:{}", item.dedupe_key, item.status.as_str()))
        .collect();
    fire_scope(
        subscriptions,
        notifier,
        ibis_search::health::HEALTH_URI,
        status,
        &global_keys,
    )
    .await;

    let mut projects: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for item in advice
        .iter()
        .filter(|item| item.scope == HealthScope::Project)
    {
        if let Some(project) = &item.project {
            projects.entry(project.clone()).or_default().push(format!(
                "{}:{}",
                item.dedupe_key,
                item.status.as_str()
            ));
        }
    }
    for (project, keys) in projects {
        let uri = ibis_search::health::project_uri(&project);
        if crate::resources::parse_uri(&uri).is_none() {
            continue;
        }
        fire_scope(subscriptions, notifier, &uri, status, &keys).await;
    }
}

async fn fire_scope(
    subscriptions: &ResourceSubscriptions,
    notifier: &mut HealthNotifier,
    uri: &str,
    status: HealthStatus,
    keys: &[String],
) {
    if !subscriptions.has_subscribers(uri) {
        return;
    }
    if notifier.should_fire(uri, status, keys, Instant::now()) {
        subscriptions.fire(uri).await;
    }
}

/// `ibis://health` URI used by tests and the collector.
pub fn global_uri() -> &'static str {
    ibis_search::health::HEALTH_URI
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::health::{HealthStatus, Severity};

    fn keys(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn fires_on_status_change_and_new_advice_only() {
        let mut notifier = HealthNotifier::default();
        let t0 = Instant::now();
        assert!(notifier.should_fire("ibis://health", HealthStatus::Ok, &[], t0));
        assert!(!notifier.should_fire(
            "ibis://health",
            HealthStatus::Ok,
            &[],
            t0 + Duration::from_secs(1)
        ));
        // A status change inside the window is coalesced.
        assert!(!notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &[],
            t0 + Duration::from_secs(30)
        ));
        assert!(notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &[],
            t0 + Duration::from_secs(61)
        ));
        // A new warn/error advice key fires after the window.
        assert!(notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &keys(&["review_backlog"]),
            t0 + Duration::from_secs(122)
        ));
        assert!(!notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &keys(&["review_backlog"]),
            t0 + Duration::from_secs(123)
        ));
    }

    #[test]
    fn info_advice_never_fires() {
        let mut notifier = HealthNotifier::default();
        let t0 = Instant::now();
        assert!(notifier.should_fire("ibis://health", HealthStatus::Ok, &[], t0));
        // The collector passes only warn/error keys; an info-only change is an
        // empty key list and therefore not a new-advice change.
        assert!(!notifier.should_fire(
            "ibis://health",
            HealthStatus::Ok,
            &[],
            t0 + Duration::from_secs(120)
        ));
        // Severity is not part of the key: a warn key is a new advice.
        assert!(notifier.should_fire(
            "ibis://health",
            HealthStatus::Ok,
            &keys(&["dead_memory"]),
            t0 + Duration::from_secs(180)
        ));
        assert_ne!(Severity::Info.as_str(), "warn");
    }

    #[test]
    fn scopes_are_independent() {
        let mut notifier = HealthNotifier::default();
        let t0 = Instant::now();
        assert!(notifier.should_fire("ibis://health", HealthStatus::Ok, &[], t0));
        assert!(notifier.should_fire(
            "ibis://health/ibis",
            HealthStatus::Degraded,
            &[],
            t0 + Duration::from_secs(1)
        ));
    }

    #[test]
    fn advice_lifecycle_change_or_removal_fires_once() {
        let mut notifier = HealthNotifier::default();
        let t0 = Instant::now();
        assert!(notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &keys(&["a:open"]),
            t0
        ));
        assert!(!notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &keys(&["a:open"]),
            t0 + Duration::from_secs(1)
        ));
        // open -> acknowledged is a lifecycle signature change.
        assert!(notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &keys(&["a:acknowledged"]),
            t0 + Duration::from_secs(61)
        ));
        // Dismissed/applied rows leave the open set entirely.
        assert!(notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &[],
            t0 + Duration::from_secs(122)
        ));
        assert!(!notifier.should_fire(
            "ibis://health",
            HealthStatus::Degraded,
            &[],
            t0 + Duration::from_secs(123)
        ));
    }

    #[test]
    fn global_uri_is_the_resource_uri() {
        assert_eq!(global_uri(), "ibis://health");
    }
}
