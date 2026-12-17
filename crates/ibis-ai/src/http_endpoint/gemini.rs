//! Gemini wire dialect: `POST {base}/v1beta/models/{model}:generateContent`,
//! `:embedContent` and `:batchEmbedContents`.
//!
//! This dialect is only used by [`HttpEndpointProvider`]; the legacy
//! [`crate::GeminiProvider`] keeps its multi-key worker pool, pacing and usage
//! store untouched.

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::error::AiError;
use crate::types::{Candidate, Content, GenerationConfig, UsageMetadata};

use super::{
    merge_extra_body, validate_embeddings, EmbedUsage, HttpEndpointProvider, EMBED_BATCH_LIMIT,
};

#[derive(Debug, Deserialize)]
struct GenerateResponse {
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(rename = "usageMetadata", default)]
    usage_metadata: Option<UsageMetadata>,
}

#[derive(Debug, Deserialize, Default)]
struct GeminiEmbedding {
    #[serde(default)]
    values: Vec<f32>,
}

#[derive(Debug, Deserialize)]
struct EmbedContentResponse {
    #[serde(default)]
    embedding: GeminiEmbedding,
}

#[derive(Debug, Deserialize)]
struct BatchEmbedResponse {
    #[serde(default)]
    embeddings: Vec<GeminiEmbedding>,
}

/// Returns the API root, accepting a base that already ends with `/v1beta`
/// (or `/v1beta/models`), and respecting an explicit `/v1` base.
fn api_root(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1beta") || base.ends_with("/v1") {
        base.to_string()
    } else if let Some(stripped) = base.strip_suffix("/v1beta/models") {
        format!("{stripped}/v1beta")
    } else if let Some(stripped) = base.strip_suffix("/v1/models") {
        format!("{stripped}/v1")
    } else {
        format!("{base}/v1beta")
    }
}

/// Returns `(bare_model, models/<bare_model>)`.
fn model_parts(model: &str) -> (String, String) {
    let trimmed = model.trim();
    let bare = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    (bare.to_string(), format!("models/{bare}"))
}

fn text_part(text: &str) -> Value {
    serde_json::json!([{ "text": text }])
}

fn message(role: &str, text: &str) -> Value {
    serde_json::json!({ "role": role, "parts": text_part(text) })
}

pub(super) async fn generate(
    provider: &HttpEndpointProvider,
    contents: &[Content],
    config: GenerationConfig,
) -> Result<Candidate, AiError> {
    let (bare_model, _) = model_parts(provider.model());
    let mut out_contents = Vec::with_capacity(contents.len());
    let mut system_parts = Vec::new();
    for content in contents {
        let text = content.joined_text();
        match content.role.as_str() {
            "system" => {
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            "model" | "assistant" => out_contents.push(message("model", &text)),
            _ => out_contents.push(message("user", &text)),
        }
    }

    let mut body = Map::new();
    body.insert("contents".to_string(), Value::Array(out_contents));
    if !system_parts.is_empty() {
        body.insert(
            "systemInstruction".to_string(),
            serde_json::json!({ "parts": [{ "text": system_parts.join("\n\n") }] }),
        );
    }
    let mut generation = Map::new();
    if config.temperature > 0.0 {
        generation.insert("temperature".to_string(), Value::from(config.temperature));
    }
    if config.max_output_tokens > 0 {
        generation.insert(
            "maxOutputTokens".to_string(),
            Value::from(config.max_output_tokens),
        );
    }
    if !generation.is_empty() {
        body.insert("generationConfig".to_string(), Value::Object(generation));
    }
    let body = merge_extra_body(Value::Object(body), &provider.cfg.extra_body);

    let url = format!(
        "{}/models/{bare_model}:generateContent",
        api_root(provider.base_url())
    );
    let raw = provider.post_json(url, &[], body).await?;
    let parsed: GenerateResponse = serde_json::from_slice(&raw).map_err(|error| {
        AiError::other(format!(
            "{}: invalid generateContent response: {error}",
            provider.name()
        ))
    })?;
    let mut candidate =
        parsed.candidates.into_iter().next().ok_or_else(|| {
            AiError::other(format!("{}: no candidates returned", provider.name()))
        })?;
    if candidate.finish_reason.is_empty() {
        candidate.finish_reason = "STOP".to_string();
    }
    candidate.usage_metadata = parsed.usage_metadata;
    Ok(candidate)
}

/// One `embedContent` request object (also used as each
/// `batchEmbedContents` item).
fn embedding_request(provider: &HttpEndpointProvider, model: &str, text: &str) -> Value {
    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(model.to_string()));
    body.insert(
        "content".to_string(),
        serde_json::json!({ "parts": [{ "text": text }] }),
    );
    if let Some(dimensions) = provider.dimensions() {
        body.insert("outputDimensionality".to_string(), Value::from(dimensions));
    }
    Value::Object(body)
}

pub(super) async fn embed(
    provider: &HttpEndpointProvider,
    texts: &[String],
    as_array: bool,
) -> Result<(Vec<Vec<f32>>, Option<EmbedUsage>), AiError> {
    if texts.is_empty() {
        return Ok((Vec::new(), None));
    }
    let (bare_model, full_model) = model_parts(provider.model());
    let root = api_root(provider.base_url());
    let mut vectors = Vec::with_capacity(texts.len());

    if as_array {
        for chunk in texts.chunks(EMBED_BATCH_LIMIT) {
            let requests: Vec<Value> = chunk
                .iter()
                .map(|text| embedding_request(provider, &full_model, text))
                .collect();
            let mut body = Map::new();
            body.insert("requests".to_string(), Value::Array(requests));
            let body = merge_extra_body(Value::Object(body), &provider.cfg.extra_body);
            let url = format!("{root}/models/{bare_model}:batchEmbedContents");
            let raw = provider.post_json(url, &[], body).await?;
            let parsed: BatchEmbedResponse = serde_json::from_slice(&raw).map_err(|error| {
                AiError::other(format!(
                    "{}: invalid batchEmbedContents response: {error}",
                    provider.name()
                ))
            })?;
            let chunk_vectors: Vec<Vec<f32>> = parsed
                .embeddings
                .into_iter()
                .map(|embedding| embedding.values)
                .collect();
            vectors.extend(validate_embeddings(provider, chunk_vectors, chunk.len())?);
        }
    } else {
        for text in texts {
            let body = merge_extra_body(
                embedding_request(provider, &full_model, text),
                &provider.cfg.extra_body,
            );
            let url = format!("{root}/models/{bare_model}:embedContent");
            let raw = provider.post_json(url, &[], body).await?;
            let parsed: EmbedContentResponse = serde_json::from_slice(&raw).map_err(|error| {
                AiError::other(format!(
                    "{}: invalid embedContent response: {error}",
                    provider.name()
                ))
            })?;
            let chunk = validate_embeddings(provider, vec![parsed.embedding.values], 1)?;
            vectors.extend(chunk);
        }
    }
    Ok((vectors, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_root_avoids_duplicate_version() {
        assert_eq!(
            api_root("https://generativelanguage.googleapis.com"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            api_root("https://generativelanguage.googleapis.com/v1beta/"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            api_root("https://generativelanguage.googleapis.com/v1beta/models"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            api_root("https://generativelanguage.googleapis.com/v1"),
            "https://generativelanguage.googleapis.com/v1"
        );
        assert_eq!(
            api_root("https://generativelanguage.googleapis.com/v1/models"),
            "https://generativelanguage.googleapis.com/v1"
        );
    }

    #[test]
    fn model_parts_accepts_both_forms() {
        assert_eq!(
            model_parts("gemini-2.5-flash"),
            (
                "gemini-2.5-flash".to_string(),
                "models/gemini-2.5-flash".to_string()
            )
        );
        assert_eq!(
            model_parts("models/gemini-2.5-flash"),
            (
                "gemini-2.5-flash".to_string(),
                "models/gemini-2.5-flash".to_string()
            )
        );
    }
}
