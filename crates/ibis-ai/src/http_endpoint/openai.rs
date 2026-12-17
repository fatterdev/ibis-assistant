//! OpenAI wire dialect: `POST {base}/chat/completions` and
//! `POST {base}/embeddings`.
//!
//! The chat request/response mapping is the same one the original
//! `OpenAICompatProvider` implemented, including
//! `prompt_tokens_details.cached_tokens` (D13).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::AiError;
use crate::types::{Candidate, Content, GenerationConfig, Part, UsageMetadata};

use super::{
    merge_extra_body, validate_embeddings, EmbedUsage, HttpEndpointProvider, EMBED_BATCH_LIMIT,
};

const CHAT_PATH: &str = "/chat/completions";
const EMBED_PATH: &str = "/embeddings";

#[derive(Debug, Serialize)]
struct ChatReq {
    model: String,
    messages: Vec<ChatMsg>,
    #[serde(skip_serializing_if = "is_zero_f64")]
    temperature: f64,
    #[serde(skip_serializing_if = "is_zero_usize")]
    max_tokens: usize,
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct ChatMsg {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct ChatResp {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    #[serde(default)]
    message: ChatMsg,
}

/// D13: usage block of the OpenAI-compat chat response — prompt/completion
/// token counts plus `prompt_tokens_details.cached_tokens` when the endpoint
/// reports prompt-cache reads. Missing/absent fields default to 0/None so a
/// non-conforming endpoint keeps `usage_metadata` populated but cost-neutral.
#[derive(Debug, Deserialize, Default)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: i64,
    #[serde(default)]
    completion_tokens: i64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Debug, Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: i64,
}

impl OpenAiUsage {
    fn to_usage_metadata(&self) -> UsageMetadata {
        UsageMetadata {
            prompt_token_count: self.prompt_tokens,
            candidates_token_count: self.completion_tokens,
            total_token_count: self.prompt_tokens + self.completion_tokens,
            cached_content_token_count: self
                .prompt_tokens_details
                .as_ref()
                .map(|details| details.cached_tokens),
        }
    }
}

pub(super) async fn chat(
    provider: &HttpEndpointProvider,
    contents: &[Content],
    config: GenerationConfig,
) -> Result<Candidate, AiError> {
    let messages = contents
        .iter()
        .map(|content| {
            let role = match content.role.as_str() {
                "" => "user",
                "model" => "assistant",
                other => other,
            };
            ChatMsg {
                role: role.to_string(),
                content: content.joined_text(),
            }
        })
        .collect();
    let request = ChatReq {
        model: provider.model().to_string(),
        messages,
        temperature: config.temperature,
        max_tokens: config.max_output_tokens,
    };
    let body = serde_json::to_value(request).map_err(|error| {
        AiError::other(format!(
            "{}: failed to encode chat request: {error}",
            provider.name()
        ))
    })?;
    let body = merge_extra_body(body, &provider.cfg.extra_body);
    let raw = provider
        .post_json(format!("{}{CHAT_PATH}", provider.base_url()), &[], body)
        .await?;
    let parsed: ChatResp = serde_json::from_slice(&raw).map_err(|error| {
        AiError::other(format!(
            "{}: invalid chat response: {error}",
            provider.name()
        ))
    })?;
    let text = parsed
        .choices
        .first()
        .map(|choice| choice.message.content.clone())
        .unwrap_or_default();
    Ok(Candidate {
        content: Content {
            role: "model".to_string(),
            parts: vec![Part { text }],
        },
        finish_reason: "STOP".to_string(),
        usage_metadata: parsed.usage.as_ref().map(OpenAiUsage::to_usage_metadata),
    })
}

#[derive(Debug, Deserialize)]
struct EmbedResp {
    #[serde(default)]
    data: Vec<EmbedItem>,
    #[serde(default)]
    usage: Option<EmbedUsageWire>,
}

#[derive(Debug, Deserialize)]
struct EmbedItem {
    #[serde(default)]
    embedding: Vec<f32>,
    #[serde(default)]
    index: usize,
}

#[derive(Debug, Deserialize, Default)]
struct EmbedUsageWire {
    #[serde(default)]
    prompt_tokens: i64,
    #[serde(default)]
    total_tokens: i64,
}

pub(super) async fn embed(
    provider: &HttpEndpointProvider,
    texts: &[String],
    as_array: bool,
) -> Result<(Vec<Vec<f32>>, Option<EmbedUsage>), AiError> {
    if texts.is_empty() {
        return Ok((Vec::new(), None));
    }
    let mut vectors = Vec::with_capacity(texts.len());
    let mut usage = EmbedUsage::default();
    let mut saw_usage = false;
    for chunk in texts.chunks(EMBED_BATCH_LIMIT) {
        let (chunk_vectors, chunk_usage) = embed_chunk(provider, chunk, as_array).await?;
        vectors.extend(chunk_vectors);
        if let Some(chunk_usage) = chunk_usage {
            usage.add(chunk_usage);
            saw_usage = true;
        }
    }
    Ok((vectors, saw_usage.then_some(usage)))
}

async fn embed_chunk(
    provider: &HttpEndpointProvider,
    texts: &[String],
    as_array: bool,
) -> Result<(Vec<Vec<f32>>, Option<EmbedUsage>), AiError> {
    let input = if as_array || texts.len() > 1 {
        Value::Array(texts.iter().cloned().map(Value::String).collect())
    } else {
        Value::String(texts[0].clone())
    };
    let mut body = Map::new();
    body.insert(
        "model".to_string(),
        Value::String(provider.model().to_string()),
    );
    body.insert("input".to_string(), input);
    if let Some(dimensions) = provider.dimensions() {
        body.insert("dimensions".to_string(), Value::from(dimensions));
    }
    let body = merge_extra_body(Value::Object(body), &provider.cfg.extra_body);
    let raw = provider
        .post_json(format!("{}{EMBED_PATH}", provider.base_url()), &[], body)
        .await?;
    let parsed: EmbedResp = serde_json::from_slice(&raw).map_err(|error| {
        AiError::other(format!(
            "{}: invalid embedding response: {error}",
            provider.name()
        ))
    })?;

    let mut ordered: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
    for item in parsed.data {
        if item.index >= texts.len() {
            return Err(AiError::other(format!(
                "{}: embedding index {} out of range for {} inputs",
                provider.name(),
                item.index,
                texts.len()
            )));
        }
        if ordered[item.index].is_some() {
            return Err(AiError::other(format!(
                "{}: duplicate embedding index {}",
                provider.name(),
                item.index
            )));
        }
        ordered[item.index] = Some(item.embedding);
    }
    let vectors = ordered
        .into_iter()
        .enumerate()
        .map(|(index, vector)| {
            vector.ok_or_else(|| {
                AiError::other(format!(
                    "{}: missing embedding at index {index}",
                    provider.name()
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let vectors = validate_embeddings(provider, vectors, texts.len())?;
    let usage = parsed.usage.map(|usage| EmbedUsage {
        prompt_tokens: usage.prompt_tokens,
        total_tokens: usage.total_tokens,
    });
    Ok((vectors, usage))
}
