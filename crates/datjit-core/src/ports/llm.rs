use serde::{Deserialize, Serialize};

use crate::error::DatjitError;

/// Request payload sent to an LLM provider adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub json_mode: bool,
}

impl LlmRequest {
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            provider: None,
            endpoint: None,
            api_key: None,
            system_prompt: None,
            model: None,
            temperature: None,
            max_tokens: None,
            timeout_secs: None,
            json_mode: false,
        }
    }
}

/// Port trait for LLM completion providers (Ollama, OpenAI-compatible, mock, etc.).
pub trait LlmProvider: Send + Sync {
    /// Complete a prompt and return the generated text response.
    fn complete(&self, request: &LlmRequest) -> Result<String, DatjitError>;

    /// Human-readable provider identifier (e.g. `"ollama"`, `"openai"`, `"lmstudio"`).
    fn provider_name(&self) -> &str;
}
