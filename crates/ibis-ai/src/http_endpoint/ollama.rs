//! Ollama native dialect: `POST {base}/api/chat` and `POST {base}/api/embed`.
//!
//! Used only by [`HttpEndpointProvider`]; the existing
//! [`crate::OllamaProvider`]/[`crate::OllamaChatProvider`] keep their cache,
//! queue and lifecycle behavior unchanged.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::AiError;
use crate::types::{Candidate, Content, GenerationConfig, Part, UsageMetadata};

use super::{
    merge_extra_body, validate_embeddings, EmbedUsage, HttpEndpointProvider, EMBED_BATCH_LIMIT,
};

fn api_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/api") {
        format!("{base}/{path}")
    } else {
        format!("{base}/api/{path}")
    }
}

#[derive(Debug, Serialize)]
struct ChatReq {
    model: String,
    messages: Vec<ChatMsg>,
    stream: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    options: BTreeMap<String, Value>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct ChatMsg {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize, Default)]
struct ChatResp {
    #[serde(default)]
    message: ChatMsg,
    #[serde(default)]
    prompt_eval_count: i64,
    #[serde(default)]
    eval_count: i64,
}

pub(super) async fn chat(
    provider: &HttpEndpointProvider,
    contents: &[Content],
    config: GenerationConfig,
) -> Result<Candidate, AiError> {
    let messages = contents
        .iter()
        .map(|content| {
            let role = if content.role.is_empty() {
                "user"
            } else {
                content.role.as_str()
            };
            ChatMsg {
                role: role.to_string(),
                content: content.joined_text(),
            }
        })
        .collect();
    let mut options = BTreeMap::new();
    if config.temperature > 0.0 {
        options.insert("temperature".to_string(), Value::from(config.temperature));
    }
    if config.max_output_tokens > 0 {
        options.insert(
            "num_predict".to_string(),
            Value::from(config.max_output_tokens),
        );
    }
    let request = ChatReq {
        model: provider.model().to_string(),
        messages,
        stream: false,
        options,
    };
    let body = serde_json::to_value(request).map_err(|error| {
        AiError::other(format!(
            "{}: failed to encode chat request: {error}",
            provider.name()
        ))
    })?;
    let body = merge_extra_body(body, &provider.cfg.extra_body);
    let raw = provider
        .post_json(api_url(provider.base_url(), "chat"), &[], body)
        .await?;
    let parsed: ChatResp = serde_json::from_slice(&raw).map_err(|error| {
        AiError::other(format!(
            "{}: invalid chat response: {error}",
            provider.name()
        ))
    })?;
    let usage = if parsed.prompt_eval_count > 0 || parsed.eval_count > 0 {
        Some(UsageMetadata {
            prompt_token_count: parsed.prompt_eval_count,
            candidates_token_count: parsed.eval_count,
            total_token_count: parsed.prompt_eval_count + parsed.eval_count,
            cached_content_token_count: None,
        })
    } else {
        None
    };
    Ok(Candidate {
        content: Content {
            role: "model".to_string(),
            parts: vec![Part {
                text: parsed.message.content,
            }],
        },
        finish_reason: "STOP".to_string(),
        usage_metadata: usage,
    })
}

#[derive(Debug, Serialize)]
struct EmbedReq {
    model: String,
    input: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct EmbedResp {
    #[serde(default)]
    embeddings: Vec<Vec<f32>>,
    #[serde(default)]
    prompt_eval_count: Option<i64>,
}

pub(super) async fn embed(
    provider: &HttpEndpointProvider,
    texts: &[String],
) -> Result<(Vec<Vec<f32>>, Option<EmbedUsage>), AiError> {
    if texts.is_empty() {
        return Ok((Vec::new(), None));
    }
    let mut vectors = Vec::with_capacity(texts.len());
    let mut usage = EmbedUsage::default();
    let mut saw_usage = false;
    for chunk in texts.chunks(EMBED_BATCH_LIMIT) {
        let request = EmbedReq {
            model: provider.model().to_string(),
            input: chunk.to_vec(),
        };
        let body = serde_json::to_value(request).map_err(|error| {
            AiError::other(format!(
                "{}: failed to encode embedding request: {error}",
                provider.name()
            ))
        })?;
        let body = merge_extra_body(body, &provider.cfg.extra_body);
        let raw = provider
            .post_json(api_url(provider.base_url(), "embed"), &[], body)
            .await?;
        let parsed: EmbedResp = serde_json::from_slice(&raw).map_err(|error| {
            AiError::other(format!(
                "{}: invalid embedding response: {error}",
                provider.name()
            ))
        })?;
        vectors.extend(validate_embeddings(
            provider,
            parsed.embeddings,
            chunk.len(),
        )?);
        if let Some(count) = parsed.prompt_eval_count {
            usage.prompt_tokens += count;
            usage.total_tokens += count;
            saw_usage = true;
        }
    }
    Ok((vectors, saw_usage.then_some(usage)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_url_avoids_duplicate_api_prefix() {
        assert_eq!(
            api_url("http://127.0.0.1:11434", "chat"),
            "http://127.0.0.1:11434/api/chat"
        );
        assert_eq!(
            api_url("http://127.0.0.1:11434/", "embed"),
            "http://127.0.0.1:11434/api/embed"
        );
        assert_eq!(
            api_url("http://127.0.0.1:11434/api", "chat"),
            "http://127.0.0.1:11434/api/chat"
        );
    }
}
