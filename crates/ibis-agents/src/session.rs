//! Session construction and policy validation.
//!
//! Two paths share this module:
//!
//! - **Reasoning** (`max_turns == 1`): dispatched to the per-vendor strict
//!   implementations in `vendors/*` (S5). Those build a real, constrained
//!   session: no tools, one prompt, one text answer, abortable on timeout.
//! - **Delegation** (`max_turns > 1`): dispatched to the per-vendor
//!   multi-turn implementations (S6). Those run the vendor's real agent loop
//!   under the requested permission policy, report every executed tool as a
//!   `tool_events` summary (the server audits them after the turn), and expose
//!   the vendor session/thread id for checkpoint resume.
//!
//! Vendors that cannot run a delegated session in this build (pi without an
//! external sandbox runner; muse under `deny_all`) return a typed
//! [`AgentError::Unsupported`] naming the missing capability; there is no
//! silent skeleton fallback.
//!
//! `SessionRequest.prompt` carries the system prompt for reasoning sessions;
//! `AgentSession::run` receives the user turn. For delegation it is the task
//! prompt, as before.

use crate::{AgentBackend, AgentError, AgentSession, AgentVendor, Permission, SessionRequest};

/// Build a session for `request`, choosing the reasoning or delegation path.
pub(crate) async fn start_session(
    backend: &dyn AgentBackend,
    request: SessionRequest,
) -> Result<Box<dyn AgentSession>, AgentError> {
    let vendor = backend.vendor();
    let settings = backend.settings();
    let reasoning = request.max_turns <= 1;

    if !settings.enabled {
        return Err(AgentError::Denied(format!(
            "agent backend `{}` is disabled; enable it in settings before starting a session",
            vendor.key()
        )));
    }
    if reasoning {
        // The exclusion must win over any permission-policy validation: a
        // vendor that cannot guarantee zero tools is `Unsupported`, not
        // `Denied`.
        if let Some(reason) = crate::reasoning::reasoning_exclusion(vendor) {
            return Err(AgentError::Unsupported(reason.to_string()));
        }
    } else if vendor == AgentVendor::Pi && !request.sandbox {
        return Err(AgentError::Denied(
            "pi has no tool-approval gate; delegated runs require sandbox=true".to_string(),
        ));
    }
    validate_permission(vendor, request.permission)?;

    if !request.cwd.trim().is_empty() {
        let cwd = std::path::Path::new(request.cwd.trim());
        if !cwd.is_dir() {
            return Err(AgentError::NotFound(format!(
                "session cwd `{}` is not a directory",
                cwd.display()
            )));
        }
    }

    if reasoning {
        return match vendor {
            AgentVendor::Opencode => {
                crate::vendors::opencode::start_reasoning_session(backend, request).await
            }
            AgentVendor::Claude => {
                crate::vendors::claude::start_reasoning_session(backend, request).await
            }
            AgentVendor::Codex => {
                crate::vendors::codex::start_reasoning_session(backend, request).await
            }
            AgentVendor::Antigravity => {
                crate::vendors::antigravity::start_reasoning_session(backend, request).await
            }
            AgentVendor::Muse | AgentVendor::Pi => Err(AgentError::Unsupported(
                crate::reasoning::reasoning_exclusion(vendor)
                    .unwrap_or("this vendor cannot be constrained to a zero-tool reasoning turn")
                    .to_string(),
            )),
        };
    }

    match vendor {
        AgentVendor::Opencode => {
            crate::vendors::opencode::start_delegated_session(backend, request).await
        }
        AgentVendor::Claude => {
            crate::vendors::claude::start_delegated_session(backend, request).await
        }
        AgentVendor::Codex => {
            crate::vendors::codex::start_delegated_session(backend, request).await
        }
        AgentVendor::Muse => crate::vendors::muse::start_delegated_session(backend, request).await,
        AgentVendor::Pi => crate::vendors::pi::start_delegated_session(backend, request).await,
        AgentVendor::Antigravity => {
            crate::vendors::antigravity::start_delegated_session(backend, request).await
        }
    }
}

/// Reject a permission policy that a vendor cannot enforce.
pub(crate) fn validate_permission(
    vendor: AgentVendor,
    permission: Permission,
) -> Result<(), AgentError> {
    if vendor == AgentVendor::Pi && matches!(permission, Permission::Ask) {
        return Err(AgentError::Denied(
            "pi has no approval gate; `ask` cannot be enforced. Use deny_all/read_only with \
             sandbox=true, or choose another backend"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeBackend;

    fn fake(vendor: AgentVendor, enabled: bool) -> FakeBackend {
        let mut backend = FakeBackend::new(vendor);
        backend.settings.enabled = enabled;
        backend
    }

    #[tokio::test]
    async fn disabled_backend_is_denied() {
        let backend = fake(AgentVendor::Claude, false);
        let error = match start_session(&backend, SessionRequest::default()).await {
            Ok(_) => panic!("disabled backend must not start a session"),
            Err(error) => error,
        };
        assert!(matches!(error, AgentError::Denied(_)));
    }

    #[tokio::test]
    async fn pi_requires_a_sandbox() {
        let backend = fake(AgentVendor::Pi, true);
        let error = match start_session(&backend, SessionRequest::default()).await {
            Ok(_) => panic!("pi without a sandbox must not start a session"),
            Err(error) => error,
        };
        assert!(matches!(error, AgentError::Denied(_)));
    }

    #[test]
    fn pi_ask_is_rejected_by_policy_validation() {
        assert!(validate_permission(AgentVendor::Pi, Permission::Ask).is_err());
        assert!(validate_permission(AgentVendor::Pi, Permission::DenyAll).is_ok());
    }

    #[tokio::test]
    async fn reasoning_requests_for_excluded_vendors_are_typed_unsupported() {
        for vendor in [AgentVendor::Pi, AgentVendor::Muse] {
            let backend = fake(vendor, true);
            let request = SessionRequest {
                max_turns: 1,
                sandbox: false,
                // Pi + `ask` would normally be `Denied`; the reasoning
                // exclusion must win and stay a typed `Unsupported`.
                permission: Permission::Ask,
                ..SessionRequest::default()
            };
            let error = match start_session(&backend, request).await {
                Ok(_) => panic!("{vendor} must be excluded from reasoning"),
                Err(error) => error,
            };
            assert!(
                matches!(error, AgentError::Unsupported(_)),
                "{vendor}: expected Unsupported, got {error:?}"
            );
            assert!(error.to_string().contains("cannot be guaranteed"));
        }
    }

    #[tokio::test]
    async fn delegation_for_pi_names_the_missing_sandbox_runner() {
        let backend = fake(AgentVendor::Pi, true);
        let dir = tempfile::tempdir().expect("tempdir");
        let request = SessionRequest {
            cwd: dir.path().display().to_string(),
            max_turns: 40,
            sandbox: true,
            permission: Permission::ReadOnly,
            ..SessionRequest::default()
        };
        let error = match start_session(&backend, request).await {
            Ok(_) => panic!("pi delegation must be excluded without a sandbox runner"),
            Err(error) => error,
        };
        assert!(matches!(error, AgentError::Unsupported(_)));
        assert!(error.to_string().contains("sandbox"));
    }

    #[tokio::test]
    async fn delegation_for_muse_deny_all_names_the_missing_capability() {
        let backend = fake(AgentVendor::Muse, true);
        let dir = tempfile::tempdir().expect("tempdir");
        let request = SessionRequest {
            cwd: dir.path().display().to_string(),
            max_turns: 40,
            permission: Permission::DenyAll,
            ..SessionRequest::default()
        };
        let error = match start_session(&backend, request).await {
            Ok(_) => panic!("muse deny_all delegation must be excluded"),
            Err(error) => error,
        };
        assert!(matches!(error, AgentError::Unsupported(_)));
        assert!(error.to_string().contains("read"));
    }
}
