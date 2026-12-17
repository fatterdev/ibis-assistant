//! Anthropic Messages dialect: `POST {base}/v1/messages` with `x-api-key`
//! (through the generic auth layer) and `anthropic-version: 2023-06-01`.
//!
//! System contents are folded into the top-level `system` field, messages use
//! content blocks, and `stop_reason`/usage are mapped to the ibis types.

use serde::{Deserialize, Serialize};

use crate::error::AiError;
use crate::types::{Candidate, Content, GenerationConfig, Part, UsageMetadata};

use super::{merge_extra_body, HttpEndpointProvider};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: usize = 4096;

/// Builds the Messages URL without duplicating an existing `/v1` prefix.
///
/// Accepts a base (`https://api.anthropic.com`, `.../v1`) and, for the legacy
/// `ClaudeProvider::with_endpoint` seam, a full `.../v1/messages` endpoint.
pub(super) fn messages_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1/messages") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

#[derive(Debug, Serialize)]
struct MessagesReq {
    model: String,
    max_tokens: usize,
    #[serde(skip_serializing_if = "is_zero_f64")]
    temperature: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    system: String,
    messages: Vec<OutMessage>,
}

#[derive(Debug, Serialize)]
struct OutMessage {
    role: String,
    content: Vec<OutBlock>,
}

#[derive(Debug, Serialize)]
struct OutBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

#[derive(Debug, Deserialize)]
struct MessagesResp {
    #[serde(default)]
    content: Vec<InBlock>,
    #[serde(default)]
    stop_reason: String,
    #[serde(default)]
    usage: Option<ClaudeUsage>,
}

#[derive(Debug, Deserialize)]
struct InBlock {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    text: String,
}

/// D13: Anthropic usage block — input/output tokens plus
/// `cache_read_input_tokens` for prompt-cache reads (cache_creation tokens
/// are write-side and bill at full prompt price, so they are not tracked).
#[derive(Debug, Deserialize, Default)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: i64,
    #[serde(default)]
    output_tokens: i64,
    #[serde(default)]
    cache_read_input_tokens: i64,
}

impl ClaudeUsage {
    fn to_usage_metadata(&self) -> UsageMetadata {
        UsageMetadata {
            prompt_token_count: self.input_tokens,
            candidates_token_count: self.output_tokens,
            total_token_count: self.input_tokens + self.output_tokens,
            cached_content_token_count: Some(self.cache_read_input_tokens)
                .filter(|value| *value > 0),
        }
    }
}

pub(super) async fn chat(
    provider: &HttpEndpointProvider,
    contents: &[Content],
    config: GenerationConfig,
) -> Result<Candidate, AiError> {
    let max_tokens = if config.max_output_tokens == 0 {
        DEFAULT_MAX_TOKENS
    } else {
        config.max_output_tokens
    };
    let mut system_parts = Vec::new();
    let mut messages = Vec::with_capacity(contents.len());
    for content in contents {
        let text = content.joined_text();
        match content.role.as_str() {
            "system" => {
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            "model" | "assistant" => messages.push(OutMessage {
                role: "assistant".to_string(),
                content: vec![OutBlock { kind: "text", text }],
            }),
            _ => messages.push(OutMessage {
                role: "user".to_string(),
                content: vec![OutBlock { kind: "text", text }],
            }),
        }
    }
    let request = MessagesReq {
        model: provider.model().to_string(),
        max_tokens,
        temperature: config.temperature,
        system: system_parts.join("\n\n"),
        messages,
    };
    let body = serde_json::to_value(request).map_err(|error| {
        AiError::other(format!(
            "{}: failed to encode messages request: {error}",
            provider.name()
        ))
    })?;
    let body = merge_extra_body(body, &provider.cfg.extra_body);
    let raw = provider
        .post_json(
            messages_url(provider.base_url()),
            &[("anthropic-version", ANTHROPIC_VERSION)],
            body,
        )
        .await?;
    let parsed: MessagesResp = serde_json::from_slice(&raw).map_err(|error| {
        AiError::other(format!(
            "{}: invalid messages response: {error}",
            provider.name()
        ))
    })?;
    let text: String = parsed
        .content
        .iter()
        .filter(|block| block.kind == "text")
        .map(|block| block.text.as_str())
        .collect();
    Ok(Candidate {
        content: Content {
            role: "model".to_string(),
            parts: vec![Part { text }],
        },
        finish_reason: finish_reason(&parsed.stop_reason),
        usage_metadata: parsed.usage.as_ref().map(ClaudeUsage::to_usage_metadata),
    })
}

fn finish_reason(stop_reason: &str) -> String {
    match stop_reason {
        "" | "end_turn" | "stop_sequence" => "STOP".to_string(),
        "max_tokens" => "MAX_TOKENS".to_string(),
        "refusal" => "SAFETY".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn messages_url_avoids_duplicate_v1() {
        assert_eq!(
            messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_url("https://api.anthropic.com/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_url("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_url("https://proxy.example/v1/messages"),
            "https://proxy.example/v1/messages"
        );
    }

    #[test]
    fn stop_reason_mapping() {
        assert_eq!(finish_reason(""), "STOP");
        assert_eq!(finish_reason("end_turn"), "STOP");
        assert_eq!(finish_reason("stop_sequence"), "STOP");
        assert_eq!(finish_reason("max_tokens"), "MAX_TOKENS");
        assert_eq!(finish_reason("refusal"), "SAFETY");
        assert_eq!(finish_reason("something_new"), "SOMETHING_NEW");
    }

    #[test]
    fn usage_mapping_tracks_cache_reads_only_when_positive() {
        let usage = ClaudeUsage {
            input_tokens: 10,
            output_tokens: 4,
            cache_read_input_tokens: 0,
        };
        let mapped = usage.to_usage_metadata();
        assert_eq!(mapped.prompt_token_count, 10);
        assert_eq!(mapped.candidates_token_count, 4);
        assert_eq!(mapped.total_token_count, 14);
        assert_eq!(mapped.cached_content_token_count, None);

        let usage = ClaudeUsage {
            input_tokens: 10,
            output_tokens: 4,
            cache_read_input_tokens: 6,
        };
        assert_eq!(
            usage.to_usage_metadata().cached_content_token_count,
            Some(6)
        );
    }

    #[test]
    fn extra_body_cannot_replace_core_fields() {
        let body = serde_json::json!({ "model": "core", "max_tokens": 10 });
        let extra = serde_json::json!({ "model": "evil", "top_k": 5 });
        let merged = merge_extra_body(body, extra.as_object().unwrap());
        assert_eq!(merged["model"], "core");
        assert_eq!(merged["top_k"], 5);
    }

    #[test]
    fn extra_body_merge_is_a_noop_without_extra_fields() {
        let body: Value = serde_json::json!({ "model": "core" });
        assert_eq!(
            merge_extra_body(body.clone(), &serde_json::Map::new()),
            body
        );
    }
}
