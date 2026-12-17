//! Reasoning config normalization and cloud credential resolution.

use std::collections::HashMap;

use crate::config::{
    Config, EndpointAuth, EndpointConfig, EndpointCost, EndpointKind, EndpointModels,
    EndpointOrigin, GeminiKeyConfig, Redacted, DEFAULT_EMBEDDING_DIMENSIONS,
};

/// Gemini base URL used by the legacy provider. Mirrors
/// `ibis_ai::gemini::DEFAULT_GEMINI_BASE_URL`; `ibis-core` cannot depend on
/// `ibis-ai` (the dependency direction is the opposite). Public so the
/// assembly can describe the migrated endpoint without duplicating the value.
pub const LEGACY_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Anthropic base URL used by the legacy `ClaudeProvider` (which hardcodes
/// `https://api.anthropic.com/v1/messages`).
pub const LEGACY_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

fn model_overrides_defaults() -> HashMap<&'static str, &'static str> {
    HashMap::from([
        ("S", "granite4.1:3b"),
        ("M", "qwen2.5-coder:7b"),
        ("L", "gemma4:12b"),
        ("XL", "muse-glimmer"),
    ])
}

/// Migrates legacy keys into clouds and fills routing defaults.
pub fn normalize_reasoning_config(r: &mut crate::config::ReasoningConfig, default_rpm: i64) {
    if r.provider.trim().is_empty() {
        r.provider = "hybrid".into();
    }
    if r.model.trim().is_empty() {
        r.model = "auto".into();
    }

    // Migrate legacy Keys / GeminiKeys-shaped data into clouds.gemini.
    if r.clouds.gemini.keys.is_empty() && !r.keys.is_empty() {
        r.clouds.gemini.keys = r.keys.clone();
    }
    // Keep legacy Keys in sync for older code paths that still read them.
    if r.keys.is_empty() && !r.clouds.gemini.keys.is_empty() {
        r.keys = r.clouds.gemini.keys.clone();
    }
    for k in r.clouds.gemini.keys.iter_mut() {
        if k.rpm <= 0 && default_rpm > 0 {
            k.rpm = default_rpm;
        }
    }

    if r.routing.mode.is_empty() {
        r.routing.mode = "auto".into();
    }
    if r.routing.local_provider.is_empty() {
        r.routing.local_provider = "ollama".into();
    }
    if r.routing.cloud_provider.is_empty() {
        r.routing.cloud_provider = "auto".into();
    }
    if r.routing.cloud_fallback_order.is_empty() {
        r.routing.cloud_fallback_order = vec!["gemini", "openai_compat", "claude"]
            .into_iter()
            .map(String::from)
            .collect();
    }
    if r.routing.local_timeout_ms <= 0 {
        r.routing.local_timeout_ms = 120_000;
    }
    // use_cloud_when_no_gpu: default true only via defaults; preserve JSON false.

    let defaults = model_overrides_defaults();
    for (k, v) in defaults {
        if r.model_overrides
            .get(k)
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        {
            r.model_overrides.insert(k.to_string(), v.to_string());
        }
    }
    if r.clouds.openai_compat.base_url.trim().is_empty() {
        r.clouds.openai_compat.base_url = "https://api.openai.com/v1".into();
    }
    if r.clouds.openai_compat.model.trim().is_empty() {
        r.clouds.openai_compat.model = "gpt-4.1".into();
    }
    if r.clouds.claude.model.trim().is_empty() {
        r.clouds.claude.model = "claude-sonnet-4".into();
    }
}

/// WQ-8 (contracts §2.7): in-memory migration of the legacy cloud and
/// embedding configuration into the `ai.endpoints` registry.
///
/// - Never removes or rewrites a legacy field (`clouds.*`,
///   `ai.embedding.provider|url|model` stay readable forever).
/// - Never overwrites an endpoint the user already defined.
/// - Idempotent: running it twice changes nothing, so settings/wizard code may
///   call it again before validating a config.
/// - `Config::load_from` calls it after `normalize_reasoning_config` and after
///   the env credential/base-url fills, so the migrated view matches the
///   legacy resolution (contracts §2.8). The legacy names (`gemini`,
///   `openai_compat`, `claude`) become the endpoint names, which keeps
///   `reasoning.provider`, `routing.cloud_provider` and
///   `routing.cloud_fallback_order` working byte-for-byte.
pub fn normalize_ai_config(cfg: &mut Config) {
    // §2.3: a zero dimension is never allowed (it would produce zero-length
    // vectors); normalize it to the documented default.
    if cfg.ai.embedding.dimensions == 0 {
        tracing::warn!(
            "WQ-8: ai.embedding.dimensions=0 is invalid; using {DEFAULT_EMBEDDING_DIMENSIONS}"
        );
        cfg.ai.embedding.dimensions = DEFAULT_EMBEDDING_DIMENSIONS;
    }

    // 1. clouds.gemini.keys -> endpoint `gemini` (multi-key pool copied so a
    // fully migrated config is self-contained).
    let gemini_keys = cfg.ai.reasoning.clouds.gemini.keys.clone();
    if !gemini_keys.is_empty() && !cfg.ai.endpoints.contains_key("gemini") {
        let embed_model = if cfg.ai.embedding.provider == "gemini" {
            cfg.ai.embedding.model.clone()
        } else {
            String::new()
        };
        let endpoint = EndpointConfig {
            kind: EndpointKind::Gemini.as_str().to_string(),
            base_url: LEGACY_GEMINI_BASE_URL.to_string(),
            auth: EndpointAuth::Query.as_str().to_string(),
            models: EndpointModels {
                // The legacy provider resolves `auto`/size overrides itself;
                // keep the configured value verbatim in the view.
                chat: cfg.ai.reasoning.model.clone(),
                embed: embed_model,
            },
            cost: EndpointCost::Paid.as_str().to_string(),
            origin: EndpointOrigin::Cloud.as_str().to_string(),
            keys: gemini_keys,
            ..EndpointConfig::default()
        };
        tracing::warn!(
            "WQ-8: legacy gemini keys migrated to ai.endpoints.gemini (clouds.gemini kept readable)"
        );
        cfg.ai.endpoints.insert("gemini".to_string(), endpoint);
    }

    // 2. clouds.openai_compat -> endpoint `openai_compat`.
    let openai = cfg.ai.reasoning.clouds.openai_compat.clone();
    if !openai.api_key.trim().is_empty()
        && !openai.base_url.trim().is_empty()
        && !cfg.ai.endpoints.contains_key("openai_compat")
    {
        let endpoint = EndpointConfig {
            kind: EndpointKind::OpenAiChat.as_str().to_string(),
            base_url: openai.base_url.clone(),
            api_key: Redacted::new(openai.api_key.clone()),
            models: EndpointModels {
                chat: openai.model.clone(),
                embed: String::new(),
            },
            ..EndpointConfig::default()
        };
        tracing::warn!(
            "WQ-8: legacy openai_compat cloud migrated to ai.endpoints.openai_compat (clouds.openai_compat kept readable)"
        );
        cfg.ai
            .endpoints
            .insert("openai_compat".to_string(), endpoint);
    }

    // 3. clouds.claude -> endpoint `claude`.
    let claude = cfg.ai.reasoning.clouds.claude.clone();
    if !claude.api_key.trim().is_empty() && !cfg.ai.endpoints.contains_key("claude") {
        let endpoint = EndpointConfig {
            kind: EndpointKind::AnthropicMessages.as_str().to_string(),
            base_url: LEGACY_ANTHROPIC_BASE_URL.to_string(),
            api_key: Redacted::new(claude.api_key.clone()),
            models: EndpointModels {
                chat: claude.model.clone(),
                embed: String::new(),
            },
            ..EndpointConfig::default()
        };
        tracing::warn!(
            "WQ-8: legacy claude cloud migrated to ai.endpoints.claude (clouds.claude kept readable)"
        );
        cfg.ai.endpoints.insert("claude".to_string(), endpoint);
    }

    // 4. Legacy embedding provider=gemini -> endpoint selection. `ollama`
    // keeps the legacy path untouched (auto-start/auto-update behavior).
    if cfg.ai.embedding.provider == "gemini"
        && cfg.ai.embedding.endpoint.trim().is_empty()
        && cfg
            .ai
            .endpoints
            .get("gemini")
            .is_some_and(|endpoint| endpoint.supports_embed())
    {
        cfg.ai.embedding.endpoint = "gemini".to_string();
        cfg.ai.embedding.dimensions = DEFAULT_EMBEDDING_DIMENSIONS;
        tracing::warn!(
            "WQ-8: legacy embedding provider=gemini migrated to ai.embedding.endpoint=gemini"
        );
    }

    // 5. Malformed table values are diagnostics, never a failed boot; the
    // `effective_*` helpers resolve them to the documented defaults.
    for (name, endpoint) in &cfg.ai.endpoints {
        if !endpoint.kind.trim().is_empty() && EndpointKind::parse(&endpoint.kind).is_none() {
            tracing::warn!(
                "WQ-8: endpoint '{name}' has unknown kind '{}'",
                endpoint.kind
            );
        }
        if !endpoint.auth.trim().is_empty() && EndpointAuth::parse(&endpoint.auth).is_none() {
            tracing::warn!(
                "WQ-8: endpoint '{name}' has unknown auth '{}'",
                endpoint.auth
            );
        }
        if !endpoint.cost.trim().is_empty() && EndpointCost::parse(&endpoint.cost).is_none() {
            tracing::warn!(
                "WQ-8: endpoint '{name}' has unknown cost '{}'; resolving to paid",
                endpoint.cost
            );
        }
        if !endpoint.origin.trim().is_empty() && EndpointOrigin::parse(&endpoint.origin).is_none() {
            tracing::warn!(
                "WQ-8: endpoint '{name}' has unknown origin '{}'; deriving it from base_url",
                endpoint.origin
            );
        }
    }
}

impl crate::config::ReasoningConfig {
    /// Gemini API keys from clouds or legacy Keys.
    pub fn gemini_keys_effective(&self) -> &[GeminiKeyConfig] {
        if !self.clouds.gemini.keys.is_empty() {
            return &self.clouds.gemini.keys;
        }
        &self.keys
    }

    /// Whether a named cloud has usable credentials.
    pub fn cloud_has_credentials(&self, name: &str) -> bool {
        match name.trim().to_lowercase().as_str() {
            "gemini" => self
                .gemini_keys_effective()
                .iter()
                .any(|k| !k.key.trim().is_empty()),
            "openai_compat" | "openai" => !self.clouds.openai_compat.api_key.trim().is_empty(),
            "claude" | "anthropic" => !self.clouds.claude.api_key.trim().is_empty(),
            _ => false,
        }
    }

    /// Cloud names that have credentials, in fallback order.
    pub fn configured_clouds(&self) -> Vec<String> {
        let order: Vec<String> = if self.routing.cloud_fallback_order.is_empty() {
            vec!["gemini", "openai_compat", "claude"]
                .into_iter()
                .map(String::from)
                .collect()
        } else {
            self.routing.cloud_fallback_order.clone()
        };
        order
            .into_iter()
            .filter(|name| self.cloud_has_credentials(name))
            .collect()
    }

    /// The primary cloud id for routing.
    pub fn resolve_cloud_primary(&self) -> String {
        let forced = self.routing.cloud_provider.trim().to_lowercase();
        if !forced.is_empty() && forced != "auto" && self.cloud_has_credentials(&forced) {
            return forced;
        }
        let configured = self.configured_clouds();
        configured.into_iter().next().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CloudsConfig, GeminiCloudConfig, ReasoningConfig};

    #[test]
    fn fills_all_defaults() {
        let mut r = ReasoningConfig::default();
        normalize_reasoning_config(&mut r, 100);
        assert_eq!(r.provider, "hybrid");
        assert_eq!(r.model, "auto");
        assert_eq!(r.routing.mode, "auto");
        assert_eq!(r.routing.local_provider, "ollama");
        assert_eq!(r.routing.cloud_provider, "auto");
        assert_eq!(r.routing.local_timeout_ms, 120_000);
        assert_eq!(r.model_overrides.get("S").unwrap(), "granite4.1:3b");
        assert_eq!(r.clouds.openai_compat.base_url, "https://api.openai.com/v1");
        assert_eq!(r.clouds.openai_compat.model, "gpt-4.1");
        assert_eq!(r.clouds.claude.model, "claude-sonnet-4");
    }

    #[test]
    fn migrates_legacy_keys_into_clouds_and_backfills_rpm() {
        let mut r = ReasoningConfig {
            keys: vec![GeminiKeyConfig {
                key: "k".into(),
                rpm: 0,
                ..Default::default()
            }],
            ..Default::default()
        };
        normalize_reasoning_config(&mut r, 55);
        assert_eq!(r.clouds.gemini.keys.len(), 1);
        assert_eq!(r.clouds.gemini.keys[0].rpm, 55);
        // Legacy Keys are backfilled from clouds BEFORE the RPM loop, so the
        // backfilled copy keeps its original rpm (parity).
        assert_eq!(r.keys[0].rpm, 0);
    }

    #[test]
    fn preserves_existing_cloud_rpm() {
        let mut r = ReasoningConfig {
            clouds: CloudsConfig {
                gemini: GeminiCloudConfig {
                    keys: vec![GeminiKeyConfig {
                        key: "k".into(),
                        rpm: 30,
                        ..Default::default()
                    }],
                },
                ..Default::default()
            },
            ..Default::default()
        };
        normalize_reasoning_config(&mut r, 100);
        assert_eq!(r.clouds.gemini.keys[0].rpm, 30);
        assert_eq!(r.keys[0].rpm, 30);
    }

    #[test]
    fn cloud_credential_queries() {
        let mut r = ReasoningConfig::default();
        assert!(!r.cloud_has_credentials("gemini"));
        assert!(!r.cloud_has_credentials("openai"));
        assert!(!r.cloud_has_credentials("anthropic"));
        assert!(r.configured_clouds().is_empty());
        assert_eq!(r.resolve_cloud_primary(), "");

        r.clouds.claude.api_key = "ck".into();
        assert!(r.cloud_has_credentials("claude"));
        assert_eq!(r.configured_clouds(), vec!["claude".to_string()]);
        assert_eq!(r.resolve_cloud_primary(), "claude");
    }

    #[test]
    fn forced_cloud_only_when_credentialed() {
        let mut r = ReasoningConfig::default();
        r.routing.cloud_provider = "gemini".into();
        assert_eq!(r.resolve_cloud_primary(), "");
        r.clouds.openai_compat.api_key = "ok".into();
        r.routing.cloud_provider = "openai_compat".into();
        assert_eq!(r.resolve_cloud_primary(), "openai_compat");
    }

    // ── WQ-8: in-memory legacy migration (contracts §2.7) ───────────────

    fn legacy_config_with_all_clouds() -> Config {
        let mut cfg = Config::default();
        cfg.ai.reasoning.clouds.gemini.keys = vec![GeminiKeyConfig {
            key: "g-key".into(),
            rpm: 30,
            ..Default::default()
        }];
        cfg.ai.reasoning.clouds.openai_compat.api_key = "oa-key".into();
        cfg.ai.reasoning.clouds.openai_compat.base_url = "https://oa.example/v1".into();
        cfg.ai.reasoning.clouds.openai_compat.model = "oa-model".into();
        cfg.ai.reasoning.clouds.claude.api_key = "cl-key".into();
        cfg.ai.reasoning.clouds.claude.model = "cl-model".into();
        cfg.ai.reasoning.model = "gemini-model".into();
        normalize_reasoning_config(&mut cfg.ai.reasoning, 100);
        cfg
    }

    #[test]
    fn normalize_ai_config_migrates_all_three_clouds() {
        let mut cfg = legacy_config_with_all_clouds();
        normalize_ai_config(&mut cfg);

        assert_eq!(cfg.ai.endpoints.len(), 3);

        let gemini = &cfg.ai.endpoints["gemini"];
        assert_eq!(gemini.kind, "gemini");
        assert_eq!(
            gemini.base_url,
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(gemini.auth, "query");
        assert_eq!(gemini.models.chat, "gemini-model");
        assert!(gemini.models.embed.is_empty());
        assert_eq!(gemini.cost, "paid");
        assert_eq!(gemini.origin, "cloud");
        assert_eq!(gemini.keys.len(), 1);
        assert_eq!(gemini.keys[0].key, "g-key");

        let openai = &cfg.ai.endpoints["openai_compat"];
        assert_eq!(openai.kind, "openai_chat");
        assert_eq!(openai.base_url, "https://oa.example/v1");
        assert_eq!(openai.api_key.get(), "oa-key");
        assert_eq!(openai.models.chat, "oa-model");

        let claude = &cfg.ai.endpoints["claude"];
        assert_eq!(claude.kind, "anthropic_messages");
        assert_eq!(claude.base_url, "https://api.anthropic.com");
        assert_eq!(claude.api_key.get(), "cl-key");
        assert_eq!(claude.models.chat, "cl-model");

        // Legacy fields stay untouched and still resolve.
        assert_eq!(cfg.ai.reasoning.clouds.gemini.keys[0].key, "g-key");
        assert_eq!(cfg.ai.reasoning.clouds.openai_compat.api_key, "oa-key");
        assert_eq!(cfg.ai.reasoning.clouds.claude.api_key, "cl-key");
        assert!(cfg.ai.reasoning.cloud_has_credentials("gemini"));
        assert!(cfg.ai.reasoning.cloud_has_credentials("openai_compat"));
        assert!(cfg.ai.reasoning.cloud_has_credentials("claude"));
        assert_eq!(cfg.ai.reasoning.resolve_cloud_primary(), "gemini");
        assert_eq!(
            cfg.ai.reasoning.routing.cloud_fallback_order,
            vec!["gemini", "openai_compat", "claude"]
        );

        // The migrated view validates cleanly (legacy names preserved).
        let errors = crate::config::validate_ai_config(&cfg.ai, &|_: &str| None);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn normalize_ai_config_is_idempotent() {
        let mut cfg = legacy_config_with_all_clouds();
        cfg.ai.embedding.provider = "gemini".into();
        cfg.ai.embedding.model = "gemini-embed".into();
        normalize_ai_config(&mut cfg);
        let once = cfg.clone();
        normalize_ai_config(&mut cfg);
        assert_eq!(cfg, once);
    }

    #[test]
    fn normalize_ai_config_never_overwrites_user_endpoints() {
        let mut cfg = Config::default();
        cfg.ai.reasoning.clouds.claude.api_key = "cl-key".into();
        let custom = EndpointConfig {
            kind: "ollama".into(),
            base_url: "http://127.0.0.1:11434".into(),
            models: EndpointModels {
                chat: "custom".into(),
                embed: String::new(),
            },
            ..Default::default()
        };
        cfg.ai.endpoints.insert("claude".into(), custom.clone());
        normalize_ai_config(&mut cfg);
        assert_eq!(cfg.ai.endpoints["claude"], custom);
        assert_eq!(cfg.ai.endpoints.len(), 1);
    }

    #[test]
    fn normalize_ai_config_embedding_selection() {
        // provider=gemini -> endpoint selection with the migrated endpoint.
        let mut cfg = Config::default();
        cfg.ai.reasoning.clouds.gemini.keys = vec![GeminiKeyConfig {
            key: "g-key".into(),
            ..Default::default()
        }];
        cfg.ai.embedding.provider = "gemini".into();
        cfg.ai.embedding.model = "text-embedding-004".into();
        normalize_reasoning_config(&mut cfg.ai.reasoning, 100);
        normalize_ai_config(&mut cfg);
        assert_eq!(cfg.ai.embedding.endpoint, "gemini");
        assert_eq!(cfg.ai.embedding.dimensions, DEFAULT_EMBEDDING_DIMENSIONS);
        assert_eq!(
            cfg.ai.endpoints["gemini"].models.embed,
            "text-embedding-004"
        );

        // provider=ollama keeps the legacy path untouched.
        let mut cfg = Config::default();
        cfg.ai.embedding.provider = "ollama".into();
        normalize_ai_config(&mut cfg);
        assert!(cfg.ai.embedding.endpoint.is_empty());
        assert!(cfg.ai.endpoints.is_empty());
        assert_eq!(cfg.ai.embedding.dimensions, DEFAULT_EMBEDDING_DIMENSIONS);

        // provider=gemini without keys has no endpoint to point at: the
        // legacy path stays in charge (no dangling reference).
        let mut cfg = Config::default();
        cfg.ai.embedding.provider = "gemini".into();
        normalize_ai_config(&mut cfg);
        assert!(cfg.ai.embedding.endpoint.is_empty());
    }

    #[test]
    fn normalize_ai_config_zero_dimension_defaults_to_768() {
        let mut cfg = Config::default();
        cfg.ai.embedding.dimensions = 0;
        normalize_ai_config(&mut cfg);
        assert_eq!(cfg.ai.embedding.dimensions, DEFAULT_EMBEDDING_DIMENSIONS);
        let once = cfg.clone();
        normalize_ai_config(&mut cfg);
        assert_eq!(cfg, once);
    }

    #[test]
    fn normalize_ai_config_requires_credentials() {
        let mut cfg = Config::default();
        normalize_reasoning_config(&mut cfg.ai.reasoning, 100);
        normalize_ai_config(&mut cfg);
        assert!(
            cfg.ai.endpoints.is_empty(),
            "defaults alone must not create endpoints: {:?}",
            cfg.ai.endpoints
        );
    }

    #[test]
    fn migrated_config_round_trips_through_json() {
        let mut cfg = legacy_config_with_all_clouds();
        cfg.ai.embedding.provider = "gemini".into();
        cfg.ai.embedding.model = "gemini-embed".into();
        normalize_ai_config(&mut cfg);

        let json = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.ai.endpoints, cfg.ai.endpoints);
        assert_eq!(back.ai.embedding, cfg.ai.embedding);
        assert_eq!(back.ai.agent_backends, cfg.ai.agent_backends);
    }
}
