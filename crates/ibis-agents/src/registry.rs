//! Backend registry (frozen contract §4.2).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::vendors;
use crate::{AgentBackend, AgentVendor, BackendSettings, Detection};

/// All six vendors, materialized with per-key defaults.
pub struct AgentRegistry {
    backends: BTreeMap<String, Arc<dyn AgentBackend>>,
}

impl AgentRegistry {
    /// Build all six backends. Missing settings fall back to
    /// [`BackendSettings::for_vendor`]; unknown keys in `settings` are ignored.
    pub fn from_settings(settings: &BTreeMap<String, BackendSettings>) -> Self {
        let backends: BTreeMap<String, Arc<dyn AgentBackend>> = AgentVendor::all()
            .into_iter()
            .map(|vendor| {
                let backend_settings = settings
                    .get(vendor.key())
                    .cloned()
                    .unwrap_or_else(|| BackendSettings::for_vendor(vendor));
                let backend = vendors::build_backend(vendor, backend_settings);
                (vendor.key().to_string(), backend)
            })
            .collect();
        Self { backends }
    }

    /// Build a registry from explicit backends (tests, custom adapters).
    /// Later entries win when two backends report the same vendor key.
    pub fn with_backends(backends: Vec<Arc<dyn AgentBackend>>) -> Self {
        let backends = backends
            .into_iter()
            .map(|backend| (backend.vendor().key().to_string(), backend))
            .collect();
        Self { backends }
    }

    pub fn backend(&self, key: &str) -> Option<Arc<dyn AgentBackend>> {
        self.backends.get(key).cloned()
    }

    pub fn keys(&self) -> Vec<String> {
        self.backends.keys().cloned().collect()
    }

    pub async fn detect_all(&self) -> Vec<(String, Detection)> {
        let mut out = Vec::with_capacity(self.backends.len());
        for (key, backend) in &self.backends {
            out.push((key.clone(), backend.detect().await));
        }
        out
    }

    /// Idempotent: every backend's shutdown must tolerate repeated calls.
    pub async fn shutdown(&self) {
        for backend in self.backends.values() {
            backend.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeBackend;

    #[test]
    fn from_settings_materializes_all_six_keys_with_defaults() {
        let registry = AgentRegistry::from_settings(&BTreeMap::new());
        assert_eq!(
            registry.keys(),
            vec![
                "antigravity".to_string(),
                "claude".to_string(),
                "codex".to_string(),
                "muse".to_string(),
                "opencode".to_string(),
                "pi".to_string(),
            ]
        );

        let opencode = registry.backend("opencode").expect("opencode");
        assert_eq!(
            opencode.settings(),
            &BackendSettings::for_vendor(AgentVendor::Opencode)
        );
        assert!(opencode.settings().auto_start);
        assert!(!opencode.settings().enabled);

        let pi = registry.backend("pi").expect("pi");
        assert_eq!(
            pi.settings().permissions.delegation,
            crate::Permission::DenyAll
        );
    }

    #[test]
    fn from_settings_uses_provided_values_and_ignores_unknown_keys() {
        let mut settings = BTreeMap::new();
        settings.insert(
            "claude".to_string(),
            BackendSettings {
                enabled: true,
                binary: "/opt/claude".to_string(),
                ..BackendSettings::for_vendor(AgentVendor::Claude)
            },
        );
        settings.insert(
            "not-a-vendor".to_string(),
            BackendSettings::for_vendor(AgentVendor::Claude),
        );

        let registry = AgentRegistry::from_settings(&settings);
        let claude = registry.backend("claude").expect("claude");
        assert!(claude.settings().enabled);
        assert_eq!(claude.settings().binary, "/opt/claude");
        assert!(registry.backend("not-a-vendor").is_none());
    }

    #[test]
    fn with_backends_keys_by_vendor() {
        let claude = Arc::new(FakeBackend::new(AgentVendor::Claude)) as Arc<dyn AgentBackend>;
        let pi = Arc::new(FakeBackend::new(AgentVendor::Pi)) as Arc<dyn AgentBackend>;
        let registry = AgentRegistry::with_backends(vec![claude, pi]);
        assert_eq!(
            registry.keys(),
            vec!["claude".to_string(), "pi".to_string()]
        );
        assert!(registry.backend("claude").is_some());
        assert!(registry.backend("codex").is_none());
    }

    #[tokio::test]
    async fn detect_all_covers_every_key() {
        let registry = AgentRegistry::with_backends(vec![
            Arc::new(FakeBackend::new(AgentVendor::Claude)) as Arc<dyn AgentBackend>,
            Arc::new(FakeBackend::new(AgentVendor::Pi)) as Arc<dyn AgentBackend>,
        ]);
        let detections = registry.detect_all().await;
        assert_eq!(detections.len(), 2);
        assert!(detections.iter().all(|(_, detection)| detection.found));
    }

    #[tokio::test]
    async fn shutdown_is_idempotent() {
        let claude = FakeBackend::new(AgentVendor::Claude);
        let shutdowns = Arc::clone(&claude.shutdowns);
        let registry =
            AgentRegistry::with_backends(vec![Arc::new(claude) as Arc<dyn AgentBackend>]);

        registry.shutdown().await;
        registry.shutdown().await;
        assert_eq!(shutdowns.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
