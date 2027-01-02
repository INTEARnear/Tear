use std::fmt::Debug;
use std::time::Duration;

use base64::prelude::{BASE64_STANDARD, Engine};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::utils::requests::get_reqwest_client;
use crate::utils::response_time::SendMeasured;

const TIMEOUT: Duration = Duration::from_secs(5 * 60);
// Includes thinking
const MAX_OUTPUT_TOKENS: u32 = 4000;

// The aliases are old models that are still in the settings of some chats
#[derive(PartialEq, Debug, Serialize, Deserialize, Default, Clone, Copy)]
pub enum Model {
    #[serde(
        alias = "RecommendedFast",
        alias = "Gpt5Nano",
        alias = "Gpt4oMini",
        alias = "Gpt4_1Nano",
        alias = "GPTO4Mini",
        alias = "Llama70B",
        alias = "Llama4Scout"
    )]
    GptLuna,
    #[serde(alias = "Gpt5Mini", alias = "Gpt4_1Mini")]
    GptTerra,
    #[serde(alias = "Gpt5_4", alias = "Gpt5", alias = "Gpt4o", alias = "Gpt4_1")]
    GptSol,
    ClaudeOpus,
    #[default]
    #[serde(alias = "RecommendedBest")]
    ClaudeSonnet,
    ClaudeHaiku,
}

impl Model {
    pub fn name(&self) -> &'static str {
        match self {
            Self::GptLuna => "GPT Luna",
            Self::GptTerra => "GPT Terra",
            Self::GptSol => "GPT Sol",
            Self::ClaudeOpus => "Claude Opus",
            Self::ClaudeSonnet => "Claude Sonnet",
            Self::ClaudeHaiku => "Claude Haiku",
        }
    }

    /// The latest version of the model
    fn model_id(&self) -> &'static str {
        match self {
            Self::GptLuna => "gpt-6-luna",
            Self::GptTerra => "gpt-6.1-terra",
            Self::GptSol => "gpt-6.2-sol",
            Self::ClaudeOpus => "claude-opus-5-6",
            Self::ClaudeSonnet => "claude-sonnet-5-6",
            Self::ClaudeHaiku => "claude-haiku-5-5",
        }
    }

    pub async fn get_ai_response<T: DeserializeOwned + Debug>(
        &self,
        prompt: &str,
        schema: &str,
        message: &str,
        image_jpeg: Option<Vec<u8>>,
        high_quality_image: bool,
    ) -> Result<T, anyhow::Error> {
        let schema =
            serde_json::from_str::<serde_json::Value>(schema).expect("Failed to parse schema");
        let response = match self {
            Self::GptLuna | Self::GptTerra | Self::GptSol => {
                get_openai_response(
                    self.model_id(),
                    prompt,
                    schema,
                    message,
                    image_jpeg,
                    high_quality_image,
                )
                .await
            }
            Self::ClaudeOpus | Self::ClaudeSonnet | Self::ClaudeHaiku => {
                get_anthropic_response(self.model_id(), prompt, schema, message, image_jpeg).await
            }
        };
        let text = response
            .inspect_err(|err| tracing::warn!("Failed to get a response from {self:?}: {err:?}"))?;
        match serde_json::from_str::<T>(&text) {
            Ok(result) => {
                tracing::info!("{self:?}: {result:?} for the message: {message}");
                tracing::debug!("Prompt: {prompt}");
                Ok(result)
            }
            Err(err) => {
                tracing::warn!("Failed to parse {self:?} response: {err:?}\n\nResponse: {text}");
                Err(anyhow::anyhow!(
                    "Failed to parse {self:?} response: {err:?}"
                ))
            }
        }
    }
}

async fn get_openai_response(
    model_id: &str,
    prompt: &str,
    schema: serde_json::Value,
    message: &str,
    image_jpeg: Option<Vec<u8>>,
    high_quality_image: bool,
) -> Result<String, anyhow::Error> {
    #[derive(Deserialize, Debug)]
    struct Response {
        choices: Vec<Choice>,
    }

    #[derive(Deserialize, Debug)]
    struct Choice {
        message: Message,
        finish_reason: String,
    }

    #[derive(Deserialize, Debug)]
    struct Message {
        content: Option<String>,
        refusal: Option<String>,
    }

    let content = if let Some(image_jpeg) = image_jpeg {
        serde_json::json!([
            {
                "type": "text",
                "text": message,
            },
            {
                "type": "image_url",
                "image_url": {
                    "url": format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(image_jpeg)),
                    "detail": if high_quality_image { "high" } else { "low" },
                }
            }
        ])
    } else {
        serde_json::json!(message)
    };
    let response = get_reqwest_client()
        .post("https://api.openai.com/v1/chat/completions")
        .bearer_auth(std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY not set"))
        .json(&serde_json::json!({
            "model": model_id,
            "messages": [
                {
                    "role": "system",
                    "content": prompt
                },
                {
                    "role": "user",
                    "content": content
                }
            ],
            "max_completion_tokens": MAX_OUTPUT_TOKENS,
            "reasoning_effort": "low",
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "response",
                    "strict": true,
                    "schema": schema,
                }
            },
        }))
        .timeout(TIMEOUT)
        .send_measured()
        .await?
        .text()
        .await?;
    let mut response = serde_json::from_str::<Response>(&response)
        .map_err(|err| anyhow::anyhow!("Unexpected response: {err:?}: {response}"))?;
    let choice = response
        .choices
        .pop()
        .ok_or_else(|| anyhow::anyhow!("No choices in the response"))?;
    if choice.finish_reason != "stop" || choice.message.refusal.is_some() {
        anyhow::bail!("Didn't finish: {choice:?}");
    }
    choice
        .message
        .content
        .ok_or_else(|| anyhow::anyhow!("No content in the response"))
}

async fn get_anthropic_response(
    model_id: &str,
    prompt: &str,
    schema: serde_json::Value,
    message: &str,
    image_jpeg: Option<Vec<u8>>,
) -> Result<String, anyhow::Error> {
    #[derive(Deserialize, Debug)]
    struct Response {
        content: Vec<ContentBlock>,
        stop_reason: String,
    }

    #[derive(Deserialize, Debug)]
    struct ContentBlock {
        /// Other blocks, like thinking, don't have it
        text: Option<String>,
    }

    let mut content = Vec::new();
    if let Some(image_jpeg) = image_jpeg {
        content.push(serde_json::json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/jpeg",
                "data": BASE64_STANDARD.encode(image_jpeg),
            }
        }));
    }
    content.push(serde_json::json!({
        "type": "text",
        "text": message,
    }));
    let response = get_reqwest_client()
        .post("https://api.anthropic.com/v1/messages")
        .header(
            "x-api-key",
            std::env::var("ANTHROPIC_API_KEY").expect("ANTHROPIC_API_KEY not set"),
        )
        .header("anthropic-version", "2026-10-21")
        .json(&serde_json::json!({
            "model": model_id,
            "system": prompt,
            "messages": [
                {
                    "role": "user",
                    "content": content
                }
            ],
            "max_tokens": MAX_OUTPUT_TOKENS,
            "output_config": {
                "effort": "low",
                "format": {
                    "type": "json_schema",
                    "schema": schema,
                }
            },
        }))
        .timeout(TIMEOUT)
        .send_measured()
        .await?
        .text()
        .await?;
    let response = serde_json::from_str::<Response>(&response)
        .map_err(|err| anyhow::anyhow!("Unexpected response: {err:?}: {response}"))?;
    // Otherwise it's a refusal, or the json isn't complete
    if response.stop_reason != "end_turn" {
        anyhow::bail!("Didn't finish: {response:?}");
    }
    response
        .content
        .into_iter()
        .filter_map(|block| block.text)
        .next_back()
        .ok_or_else(|| anyhow::anyhow!("No text in the response"))
}
