//! Vendor adapters over `rust-code-agent-sdks`.

pub(crate) mod antigravity;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod muse;
pub(crate) mod opencode;
pub(crate) mod pi;

/// Stops every process-wide managed server (opencode's `serve` pool). The
/// server binary calls this on graceful shutdown; tests can call it directly.
pub(crate) async fn shutdown_managed_servers() {
    opencode::shutdown_managed_servers().await;
}

use std::sync::Arc;

use crate::{AgentBackend, AgentVendor, AuthStatus, BackendSettings, Detection, HealthReport};

/// Build one adapter. Settings are already materialized by the registry.
pub(crate) fn build_backend(
    vendor: AgentVendor,
    settings: BackendSettings,
) -> Arc<dyn AgentBackend> {
    match vendor {
        AgentVendor::Claude => Arc::new(claude::ClaudeBackend::new(settings)),
        AgentVendor::Codex => Arc::new(codex::CodexBackend::new(settings)),
        AgentVendor::Opencode => Arc::new(opencode::OpencodeBackend::new(settings)),
        AgentVendor::Muse => Arc::new(muse::MuseBackend::new(settings)),
        AgentVendor::Antigravity => Arc::new(antigravity::AntigravityBackend::new(settings)),
        AgentVendor::Pi => Arc::new(pi::PiBackend::new(settings)),
    }
}

/// Compose a health report from detection + auth summary.
pub(crate) fn health_from(detection: Detection, auth: AuthStatus) -> HealthReport {
    if !detection.found {
        return HealthReport {
            healthy: false,
            detail: detection.detail,
        };
    }

    let version = if detection.version.is_empty() {
        format!("version unknown (tested {})", detection.expected_version)
    } else if detection.drift {
        format!(
            "version {} (drift; tested {})",
            detection.version, detection.expected_version
        )
    } else {
        format!("version {} (tested)", detection.version)
    };

    let auth_line = if !auth.exposed {
        if auth.detail.is_empty() {
            "auth not exposed by the SDK".to_string()
        } else {
            format!("auth not exposed by the SDK: {}", auth.detail)
        }
    } else if auth.authenticated {
        let mut who = auth.identity;
        if !auth.plan.is_empty() {
            if !who.is_empty() {
                who.push_str(", ");
            }
            who.push_str(&auth.plan);
        }
        if who.is_empty() {
            "authenticated".to_string()
        } else {
            format!("authenticated ({who})")
        }
    } else if auth.detail.is_empty() {
        "not authenticated".to_string()
    } else {
        format!("not authenticated: {}", auth.detail)
    };

    HealthReport {
        healthy: true,
        detail: format!("{version}; {auth_line}; {}", detection.detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detection(found: bool, version: &str, drift: bool) -> Detection {
        Detection {
            found,
            path: if found {
                "/fake/bin".to_string()
            } else {
                String::new()
            },
            version: version.to_string(),
            expected_version: "1.2.3".to_string(),
            drift,
            detail: "probe detail".to_string(),
        }
    }

    #[test]
    fn missing_binary_is_unhealthy() {
        let report = health_from(detection(false, "", false), AuthStatus::default());
        assert!(!report.healthy);
        assert_eq!(report.detail, "probe detail");
    }

    #[test]
    fn drift_and_auth_are_visible_in_the_detail() {
        let report = health_from(
            detection(true, "1.2.4", true),
            AuthStatus {
                exposed: true,
                authenticated: true,
                identity: "dev@example.test".to_string(),
                plan: "pro".to_string(),
                detail: "ok".to_string(),
            },
        );
        assert!(report.healthy);
        assert!(report.detail.contains("drift"));
        assert!(report.detail.contains("dev@example.test, pro"));
    }

    #[test]
    fn unauthenticated_backend_is_still_healthy_if_the_binary_works() {
        let report = health_from(
            detection(true, "1.2.3", false),
            AuthStatus {
                exposed: true,
                authenticated: false,
                detail: "bad credentials".to_string(),
                ..AuthStatus::default()
            },
        );
        assert!(report.healthy);
        assert!(report.detail.contains("not authenticated"));
    }

    #[test]
    fn unexposed_auth_is_reported_as_not_exposed_not_as_logged_out() {
        let report = health_from(
            detection(true, "1.2.3", false),
            AuthStatus {
                exposed: false,
                authenticated: false,
                detail: "not exposed by the SDK".to_string(),
                ..AuthStatus::default()
            },
        );
        assert!(report.healthy);
        assert!(report.detail.contains("auth not exposed by the SDK"));
        assert!(!report.detail.contains("not authenticated"));
    }
}
