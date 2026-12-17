//! Agent backend adapters for the six `rust-code-agent-sdks` CLIs.
//!
//! WQ-8 stage S4: detection/version drift, auth status, parkable login flows,
//! models/usage where the SDK exposes them, and health probes. Stage S5 adds
//! [`AgentReasoningProvider`]: a strict, single-turn, zero-tool
//! [`ibis_ai::AIProvider`] over a constrained vendor session. Stage S6 adds the
//! per-vendor delegated (multi-turn) sessions behind
//! [`AgentBackend::start_session`](crate::AgentBackend::start_session).
//!
//! The crate is default-on (no cargo feature-off switch); runtime degradation
//! is explicit through per-backend settings and honest
//! [`AgentError::Unsupported`] errors. Muse and pi are excluded from reasoning
//! with a typed error (see [`reasoning_exclusion`]); they remain available for
//! delegation and onboarding.
//!
//! The public API is frozen by `docs/planning/2026-11-12-wq8-contracts.md`
//! §4.2/§4.4. `ibis-ai` is used only for the `AIProvider` boundary; the config
//! schema still converts into these plain runtime types.

mod login;
mod process;
mod reasoning;
mod registry;
mod session;
pub mod testing;
mod types;
mod vendors;

pub use reasoning::{
    reasoning_exclusion, reasoning_support, supports_reasoning, AgentReasoningProvider,
    ReasoningProfile, ToolsPolicy,
};
pub use registry::AgentRegistry;
pub use types::*;

/// Stops every process-wide managed agent server (currently the opencode
/// `serve` pool). Call on graceful shutdown so no child outlives the runtime.
pub async fn shutdown_managed_servers() {
    vendors::shutdown_managed_servers().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn vendor_metadata_matches_the_contract() {
        assert_eq!(
            AgentVendor::all(),
            [
                AgentVendor::Claude,
                AgentVendor::Codex,
                AgentVendor::Opencode,
                AgentVendor::Muse,
                AgentVendor::Antigravity,
                AgentVendor::Pi,
            ]
        );
        for (vendor, key, cli) in [
            (AgentVendor::Claude, "claude", "claude"),
            (AgentVendor::Codex, "codex", "codex"),
            (AgentVendor::Opencode, "opencode", "opencode"),
            (AgentVendor::Muse, "muse", "muse"),
            (AgentVendor::Antigravity, "antigravity", "localharness"),
            (AgentVendor::Pi, "pi", "pi"),
        ] {
            assert_eq!(vendor.key(), key);
            assert_eq!(vendor.cli_name(), cli);
            assert!(!vendor.tested_version().is_empty());
        }
        assert_eq!(AgentVendor::Claude.tested_version(), "2.1.322");
        assert_eq!(AgentVendor::Codex.tested_version(), "0.167.1");
        assert_eq!(AgentVendor::Opencode.tested_version(), "1.19.5");
        assert_eq!(AgentVendor::Muse.tested_version(), "1.4.15");
        assert_eq!(AgentVendor::Antigravity.tested_version(), "0.1.23");
        assert_eq!(AgentVendor::Pi.tested_version(), "1.5.2");
    }

    #[test]
    fn permission_defaults_are_deny_all() {
        assert_eq!(Permission::default(), Permission::DenyAll);
        assert_eq!(Permissions::default().reasoning, Permission::DenyAll);
        assert_eq!(Permissions::default().delegation, Permission::Ask);
        assert_eq!(Limits::default().max_concurrent_sessions, 2);
        assert_eq!(Limits::default().timeout_secs, 180);
        assert!(!DelegationLimits::default().enabled);
        assert_eq!(DelegationLimits::default().max_turns, 40);
        assert_eq!(DelegationLimits::default().timeout_secs, 3600);
    }

    #[test]
    fn per_vendor_defaults_match_the_contract_table() {
        let claude = BackendSettings::for_vendor(AgentVendor::Claude);
        assert!(!claude.enabled);
        assert_eq!(claude.binary, "claude");
        assert!(!claude.auto_start);
        assert_eq!(claude.permissions.reasoning, Permission::DenyAll);
        assert_eq!(claude.permissions.delegation, Permission::Ask);

        let opencode = BackendSettings::for_vendor(AgentVendor::Opencode);
        assert_eq!(opencode.binary, "opencode");
        assert!(opencode.auto_start);

        let pi = BackendSettings::for_vendor(AgentVendor::Pi);
        assert_eq!(pi.permissions.delegation, Permission::DenyAll);

        let antigravity = BackendSettings::for_vendor(AgentVendor::Antigravity);
        assert_eq!(antigravity.binary, "localharness");

        assert_eq!(BackendSettings::default(), claude);
    }

    #[test]
    fn settings_serialize_with_the_settings_api_shape() {
        let settings = BackendSettings::for_vendor(AgentVendor::Opencode);
        let value = serde_json::to_value(&settings).expect("serialize");
        assert_eq!(value["enabled"], serde_json::json!(false));
        assert_eq!(value["auto_start"], serde_json::json!(true));
        assert_eq!(value["permissions"]["reasoning"], "deny_all");
        assert_eq!(value["permissions"]["delegation"], "ask");
        assert_eq!(value["limits"]["max_concurrent_sessions"], 2);
        assert_eq!(value["limits"]["timeout_secs"], 180);
        assert_eq!(value["delegation"]["max_turns"], 40);

        let round_trip: BackendSettings = serde_json::from_value(value).expect("deserialize");
        assert_eq!(round_trip, settings);
    }

    #[test]
    fn defaulted_structs_deserialize_from_partial_json() {
        let settings: BackendSettings =
            serde_json::from_str(r#"{"enabled": true, "binary": "custom"}"#).expect("settings");
        assert!(settings.enabled);
        assert_eq!(settings.binary, "custom");
        assert_eq!(settings.permissions, Permissions::default());
        assert_eq!(settings.limits, Limits::default());

        let detection: Detection = serde_json::from_str("{}").expect("detection");
        assert_eq!(detection, Detection::default());

        let auth: AuthStatus = serde_json::from_str(r#"{"authenticated": true}"#).expect("auth");
        assert!(auth.authenticated);
        assert!(!auth.exposed);
        assert!(auth.identity.is_empty());

        let exposed: AuthStatus =
            serde_json::from_str(r#"{"exposed": true, "authenticated": true}"#).expect("auth");
        assert!(exposed.exposed);
        assert!(exposed.authenticated);
    }

    #[test]
    fn login_flow_serializes_code_required() {
        let flow = LoginFlow {
            id: "flow-1".to_string(),
            url: "https://example.test".to_string(),
            code: "ABCD-1234".to_string(),
            code_required: true,
            status: LoginStatus::AwaitingCode,
            message: "waiting".to_string(),
            ..LoginFlow::default()
        };
        let value = serde_json::to_value(&flow).expect("serialize");
        assert_eq!(value["code_required"], serde_json::json!(true));

        let partial: LoginFlow = serde_json::from_str(r#"{"id": "flow-2"}"#).expect("partial");
        assert!(!partial.code_required);
        assert_eq!(partial.status, LoginStatus::Pending);
    }

    #[test]
    fn login_status_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&LoginStatus::AwaitingCode).expect("serialize"),
            "\"awaiting_code\""
        );
        assert_eq!(
            serde_json::from_str::<LoginStatus>("\"cancelled\"").expect("deserialize"),
            LoginStatus::Cancelled
        );
        assert!(!LoginStatus::Pending.is_terminal());
        assert!(LoginStatus::Complete.is_terminal());
        assert!(LoginStatus::Failed.is_terminal());
        assert!(LoginStatus::Cancelled.is_terminal());
    }

    #[test]
    fn registry_from_settings_does_not_require_binaries() {
        let registry = AgentRegistry::from_settings(&BTreeMap::new());
        assert_eq!(registry.keys().len(), 6);
    }
}
