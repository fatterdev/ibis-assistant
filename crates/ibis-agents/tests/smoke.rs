//! Integration smoke tests for the agent adapters.
//!
//! The per-vendor tests are `#[ignore]`d and skip cleanly when the binary is
//! absent, so `cargo test` never depends on an agent install. The detection
//! report test is not ignored but only prints and never asserts availability.

use std::collections::BTreeMap;

use ibis_agents::{AgentError, AgentRegistry, AgentVendor, BackendSettings, Detection};

fn registry() -> AgentRegistry {
    AgentRegistry::from_settings(&BTreeMap::new())
}

async fn smoke_vendor(vendor: AgentVendor) {
    let registry = registry();
    let backend = registry.backend(vendor.key()).expect("backend exists");
    let detection = backend.detect().await;
    if !detection.found {
        eprintln!(
            "skip {}: binary not installed ({})",
            vendor.key(),
            detection.detail
        );
        return;
    }

    eprintln!(
        "{}: path={} version={} expected={} drift={}",
        vendor.key(),
        detection.path,
        if detection.version.is_empty() {
            "<unknown>"
        } else {
            &detection.version
        },
        detection.expected_version,
        detection.drift
    );
    if vendor != AgentVendor::Antigravity {
        assert!(
            !detection.version.is_empty(),
            "{} is present but --version produced no version",
            vendor.key()
        );
    }

    let auth = backend.auth_status().await;
    eprintln!(
        "{}: auth_exposed={} auth={} identity={:?} plan={:?} detail={}",
        vendor.key(),
        auth.exposed,
        auth.authenticated,
        auth.identity,
        auth.plan,
        auth.detail
    );

    let health = backend.health().await;
    eprintln!(
        "{}: health={} {}",
        vendor.key(),
        health.healthy,
        health.detail
    );
    assert!(health.healthy, "{} is present but unhealthy", vendor.key());

    // Unsupported is an honest answer for vendors without these surfaces.
    match backend.models().await {
        Ok(models) => eprintln!("{}: {} models", vendor.key(), models.len()),
        Err(AgentError::Unsupported(message)) => {
            eprintln!("{}: models unsupported ({message})", vendor.key())
        }
        Err(error) => eprintln!("{}: models failed ({error})", vendor.key()),
    }
    match backend.usage().await {
        Ok(Some(usage)) => eprintln!("{}: usage {:?}", vendor.key(), usage),
        Ok(None) => eprintln!("{}: no account usage exposed", vendor.key()),
        Err(AgentError::Unsupported(message)) => {
            eprintln!("{}: usage unsupported ({message})", vendor.key())
        }
        Err(error) => eprintln!("{}: usage failed ({error})", vendor.key()),
    }

    backend.shutdown().await;
    backend.shutdown().await;
}

#[tokio::test]
#[ignore = "requires the claude CLI"]
async fn smoke_claude() {
    smoke_vendor(AgentVendor::Claude).await;
}

#[tokio::test]
#[ignore = "requires the codex CLI"]
async fn smoke_codex() {
    smoke_vendor(AgentVendor::Codex).await;
}

#[tokio::test]
#[ignore = "requires the opencode CLI"]
async fn smoke_opencode() {
    smoke_vendor(AgentVendor::Opencode).await;
}

#[tokio::test]
#[ignore = "requires the muse CLI"]
async fn smoke_muse() {
    smoke_vendor(AgentVendor::Muse).await;
}

#[tokio::test]
#[ignore = "requires the localharness binary from the google-antigravity wheel"]
async fn smoke_antigravity() {
    smoke_vendor(AgentVendor::Antigravity).await;
}

#[tokio::test]
#[ignore = "requires the pi CLI"]
async fn smoke_pi() {
    smoke_vendor(AgentVendor::Pi).await;
}

/// Prints what is installed on this machine. Never fails.
#[tokio::test]
async fn detection_report() {
    let registry = registry();
    let detections: Vec<(String, Detection)> = registry.detect_all().await;
    for (key, detection) in detections {
        eprintln!(
            "{key:12} found={:5} version={:12} expected={:12} drift={:5} path={} detail={}",
            detection.found,
            if detection.version.is_empty() {
                "-"
            } else {
                &detection.version
            },
            detection.expected_version,
            detection.drift,
            if detection.path.is_empty() {
                "-"
            } else {
                &detection.path
            },
            detection.detail
        );
    }
}

#[tokio::test]
async fn missing_binary_is_graceful() {
    let settings = BackendSettings {
        enabled: true,
        binary: "ibis-definitely-not-a-real-agent-binary-xyz".to_string(),
        ..BackendSettings::for_vendor(AgentVendor::Claude)
    };
    let mut map = BTreeMap::new();
    map.insert("claude".to_string(), settings);
    let registry = AgentRegistry::from_settings(&map);
    let backend = registry.backend("claude").expect("backend");

    let detection = backend.detect().await;
    assert!(!detection.found);
    assert!(detection.detail.contains("not found"));

    let auth = backend.auth_status().await;
    assert!(auth.exposed);
    assert!(!auth.authenticated);

    let health = backend.health().await;
    assert!(!health.healthy);

    let login = backend.login_start().await;
    assert!(matches!(login, Err(AgentError::NotFound(_))));

    backend.shutdown().await;
    backend.shutdown().await;
}
