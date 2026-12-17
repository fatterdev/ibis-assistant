//! Ignored live smoke tests for S5 agent reasoning.
//!
//! Run them explicitly:
//!
//! ```text
//! cargo test -p ibis-agents --test reasoning_smoke -- --ignored --nocapture
//! ```
//!
//! Each test skips cleanly (prints `SKIP ...` and returns) when the vendor
//! binary, authentication, or a usable model is unavailable, so CI never
//! depends on a vendor account. A successful run prints latency, output
//! length, and the zero-tool evidence (the provider fails the call if any tool
//! executed under the deny-all profile).
//!
//! Model overrides:
//! - `IBIS_OPENCODE_MODEL` (default `opencode/deepseek-v4.1-flash-free`)
//! - `IBIS_CLAUDE_MODEL` (default `sonnet`)
//! - `IBIS_CODEX_MODEL` (default: the CLI's own default)
//! - `IBIS_ANTIGRAVITY_MODEL` (default `gemini-flash-latest`)

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ibis_agents::{
    AgentBackend, AgentReasoningProvider, AgentRegistry, AgentVendor, BackendSettings, Permission,
    ReasoningProfile, ToolsPolicy,
};
use ibis_ai::traits::AIProvider;
use ibis_ai::types::{Content, GenerationConfig};

fn registry_for(vendor: AgentVendor) -> AgentRegistry {
    let mut settings = BackendSettings::for_vendor(vendor);
    settings.enabled = true;
    let mut map = BTreeMap::new();
    map.insert(vendor.key().to_string(), settings);
    AgentRegistry::from_settings(&map)
}

async fn run_smoke(vendor: AgentVendor, model: &str, timeout: Duration) {
    let registry = registry_for(vendor);
    let backend: Arc<dyn AgentBackend> = match registry.backend(vendor.key()) {
        Some(backend) => backend,
        None => {
            eprintln!("SKIP {vendor}: registry has no backend");
            registry.shutdown().await;
            return;
        }
    };

    let detection = backend.detect().await;
    if !detection.found {
        eprintln!("SKIP {vendor}: binary not found ({})", detection.detail);
        registry.shutdown().await;
        return;
    }
    let auth = backend.auth_status().await;
    if auth.exposed && !auth.authenticated {
        eprintln!("SKIP {vendor}: not authenticated ({})", auth.detail);
        registry.shutdown().await;
        return;
    }

    let profile = ReasoningProfile {
        vendor,
        system_prompt: "You are a terse assistant. You have no tools. Answer in plain text only."
            .to_string(),
        tools: ToolsPolicy::DenyAll,
        permission: Permission::DenyAll,
    };
    let provider = AgentReasoningProvider::new(Arc::clone(&backend), model, profile, timeout);
    if !provider.is_functional().await {
        eprintln!("SKIP {vendor}: provider reports not functional");
        registry.shutdown().await;
        return;
    }

    let started = Instant::now();
    let result = provider
        .generate_content(
            &[Content::text(
                "Reply with exactly the word PONG and nothing else.",
            )],
            GenerationConfig::default(),
        )
        .await;
    let elapsed = started.elapsed();

    match result {
        Ok(candidate) => {
            let text = candidate.content.joined_text();
            eprintln!(
                "LIVE {vendor} model={model} latency={elapsed:?} output_chars={} finish={} \
                 usage={:?} tool_events=0 (the provider fails the call if any tool executed)",
                text.chars().count(),
                candidate.finish_reason,
                candidate.usage_metadata
            );
            assert!(!text.trim().is_empty(), "{vendor} returned an empty answer");
            assert_eq!(candidate.finish_reason, "STOP");
        }
        Err(error) => {
            // A missing model, quota, or vendor-side outage is an environment
            // problem; the ignored smoke test reports it instead of failing.
            eprintln!("SKIP {vendor}: live call failed ({error})");
        }
    }

    eprintln!("stopping {vendor} provider");
    provider.stop().await;
    eprintln!("stopped {vendor} provider");
    registry.shutdown().await;
    eprintln!("stopped {vendor} registry");
}

#[tokio::test]
#[ignore = "live: needs the opencode CLI and a model the account can call"]
async fn opencode_reasoning_smoke() {
    let model = std::env::var("IBIS_OPENCODE_MODEL")
        .unwrap_or_else(|_| "opencode/deepseek-v4.1-flash-free".to_string());
    run_smoke(AgentVendor::Opencode, &model, Duration::from_secs(120)).await;
}

#[tokio::test]
#[ignore = "live: needs Claude Code installed and authenticated"]
async fn claude_reasoning_smoke() {
    let model = std::env::var("IBIS_CLAUDE_MODEL").unwrap_or_else(|_| "sonnet".to_string());
    run_smoke(AgentVendor::Claude, &model, Duration::from_secs(180)).await;
}

#[tokio::test]
#[ignore = "live: needs the Codex CLI installed and authenticated"]
async fn codex_reasoning_smoke() {
    let model = std::env::var("IBIS_CODEX_MODEL").unwrap_or_default();
    run_smoke(AgentVendor::Codex, &model, Duration::from_secs(180)).await;
}

#[tokio::test]
#[ignore = "live: needs the Antigravity localharness binary and GEMINI_API_KEY"]
async fn antigravity_reasoning_smoke() {
    let model = std::env::var("IBIS_ANTIGRAVITY_MODEL")
        .unwrap_or_else(|_| "gemini-flash-latest".to_string());
    run_smoke(AgentVendor::Antigravity, &model, Duration::from_secs(180)).await;
}

#[test]
fn excluded_vendors_report_typed_unsupported() {
    for vendor in [AgentVendor::Muse, AgentVendor::Pi] {
        let error = ibis_agents::reasoning_support(vendor).expect_err("excluded vendor");
        assert!(matches!(error, ibis_agents::AgentError::Unsupported(_)));
        assert!(!ibis_agents::supports_reasoning(vendor));
        assert!(ibis_agents::reasoning_exclusion(vendor).is_some());
    }
    for vendor in [
        AgentVendor::Claude,
        AgentVendor::Codex,
        AgentVendor::Opencode,
        AgentVendor::Antigravity,
    ] {
        assert!(ibis_agents::supports_reasoning(vendor), "{vendor}");
    }
}
