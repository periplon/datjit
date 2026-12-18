//! Blocking HTTP adapter implementing [`LlmProvider`] for OpenAI-compatible and Ollama APIs.

use std::io::Read;
use std::time::Duration;

use datjit_core::error::DatjitError;
use datjit_core::ports::{LlmProvider, LlmRequest};
use serde::Deserialize;
use serde_json::{json, Map, Value as JsonValue};

/// Default HTTP request timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Maximum permitted HTTP response body size (4 MiB).
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// HTTP-backed [`LlmProvider`] supporting OpenAI-compatible endpoints
/// (`openai`, `lmstudio`, `lm-studio`, `vllm`) and Ollama (`/api/generate`).
#[derive(Debug, Clone)]
pub struct HttpLlmProvider {
    client: reqwest::blocking::Client,
    default_timeout: Duration,
}

impl HttpLlmProvider {
    /// Construct a new provider using [`DEFAULT_TIMEOUT_SECS`] (60s).
    pub fn new() -> Self {
        Self::with_timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    /// Construct a new provider with a custom default timeout.
    pub fn with_timeout(default_timeout: Duration) -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(default_timeout)
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self {
            client,
            default_timeout,
        }
    }

    /// Return the default timeout configured on this provider.
    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    fn complete_openai_compatible(
        &self,
        req: &LlmRequest,
        provider: &str,
    ) -> Result<String, DatjitError> {
        let model = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .ok_or_else(|| DatjitError::Generation("llm model is required".into()))?;

        let endpoint = req
            .endpoint
            .as_deref()
            .map(|e| e.trim().trim_end_matches('/'))
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| default_openai_endpoint(provider));

        let mut messages = Vec::with_capacity(2);
        if let Some(sys) = req
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            messages.push(json!({ "role": "system", "content": sys }));
        }
        messages.push(json!({ "role": "user", "content": req.prompt }));

        let mut body = Map::new();
        body.insert("model".into(), JsonValue::String(model.to_string()));
        body.insert("messages".into(), JsonValue::Array(messages));
        if let Some(temp) = req.temperature {
            body.insert("temperature".into(), json!(temp));
        }
        if let Some(max_tokens) = req.max_tokens {
            body.insert("max_tokens".into(), json!(max_tokens));
        }
        if req.json_mode {
            body.insert("response_format".into(), json!({ "type": "json_object" }));
        }

        let url = format!("{endpoint}/chat/completions");
        let api_key = resolve_api_key(req, provider);
        let parsed: OpenAiResponse = self.post_json(
            &url,
            api_key.as_deref(),
            &JsonValue::Object(body),
            req.timeout_secs,
        )?;

        let choice = parsed
            .choices
            .first()
            .ok_or_else(|| DatjitError::Generation("llm response contained no choices".into()))?;

        let content = choice
            .message
            .as_ref()
            .and_then(|m| m.content.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                choice
                    .text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                DatjitError::Generation("llm response contained empty content".into())
            })?;

        Ok(content.to_string())
    }

    fn complete_ollama(&self, req: &LlmRequest) -> Result<String, DatjitError> {
        let model = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .ok_or_else(|| DatjitError::Generation("ollama model is required".into()))?;

        let endpoint = req
            .endpoint
            .as_deref()
            .map(|e| e.trim().trim_end_matches('/'))
            .filter(|e| !e.is_empty())
            .unwrap_or("http://localhost:11434");

        let mut body = Map::new();
        body.insert("model".into(), JsonValue::String(model.to_string()));
        body.insert("prompt".into(), JsonValue::String(req.prompt.clone()));
        body.insert("stream".into(), JsonValue::Bool(false));

        if let Some(sys) = req
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("system".into(), JsonValue::String(sys.to_string()));
        }
        if req.json_mode {
            body.insert("format".into(), JsonValue::String("json".into()));
        }

        let mut options = Map::new();
        if let Some(temp) = req.temperature {
            options.insert("temperature".into(), json!(temp));
        }
        if let Some(max_tokens) = req.max_tokens {
            options.insert("num_predict".into(), json!(max_tokens));
        }
        if !options.is_empty() {
            body.insert("options".into(), JsonValue::Object(options));
        }

        let url = format!("{endpoint}/api/generate");
        let parsed: OllamaResponse =
            self.post_json(&url, None, &JsonValue::Object(body), req.timeout_secs)?;

        if let Some(err) = parsed
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Err(DatjitError::Generation(err.to_string()));
        }

        let text = parsed
            .response
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                DatjitError::Generation("ollama response contained empty content".into())
            })?;

        Ok(text.to_string())
    }

    fn post_json<T: for<'de> Deserialize<'de>>(
        &self,
        url: &str,
        bearer: Option<&str>,
        body: &JsonValue,
        timeout_secs: Option<u64>,
    ) -> Result<T, DatjitError> {
        let mut req_builder = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .json(body);

        if let Some(token) = bearer.filter(|t| !t.is_empty()) {
            req_builder = req_builder.bearer_auth(token);
        }

        if let Some(secs) = timeout_secs.filter(|&s| s > 0) {
            req_builder = req_builder.timeout(Duration::from_secs(secs));
        }

        let resp = req_builder
            .send()
            .map_err(|e| DatjitError::Generation(format!("send llm request: {e}")))?;

        let status = resp.status();
        let mut limited = resp.take((MAX_RESPONSE_BYTES + 1) as u64);
        let mut payload = Vec::new();
        limited
            .read_to_end(&mut payload)
            .map_err(|e| DatjitError::Generation(format!("read llm response: {e}")))?;

        if payload.len() > MAX_RESPONSE_BYTES {
            return Err(DatjitError::Generation(format!(
                "llm response exceeded {} byte limit",
                MAX_RESPONSE_BYTES
            )));
        }

        if !status.is_success() {
            let text = String::from_utf8_lossy(&payload);
            return Err(DatjitError::Generation(format!(
                "llm request failed: {}: {}",
                status,
                text.trim()
            )));
        }

        serde_json::from_slice(&payload)
            .map_err(|e| DatjitError::Generation(format!("decode llm response: {e}")))
    }
}

impl Default for HttpLlmProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl LlmProvider for HttpLlmProvider {
    fn complete(&self, request: &LlmRequest) -> Result<String, DatjitError> {
        if let Some(temp) = request.temperature {
            if !temp.is_finite() {
                return Err(DatjitError::Generation(
                    "llm temperature must be finite".into(),
                ));
            }
        }

        let provider = request
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("openai")
            .to_ascii_lowercase();

        match provider.as_str() {
            "openai" | "lmstudio" | "lm-studio" | "vllm" => {
                self.complete_openai_compatible(request, &provider)
            }
            "ollama" => self.complete_ollama(request),
            other => Err(DatjitError::Generation(format!(
                "unsupported llm provider: {other}"
            ))),
        }
    }

    fn provider_name(&self) -> &str {
        "http"
    }
}

/// Default OpenAI-compatible base endpoint for `provider`.
pub fn default_openai_endpoint(provider: &str) -> &'static str {
    match provider {
        "lmstudio" | "lm-studio" => "http://localhost:1234/v1",
        "vllm" => "http://localhost:8000/v1",
        _ => "https://api.openai.com/v1",
    }
}

/// Resolve the bearer API key using precedence:
/// `req.api_key` -> `OPENAI_API_KEY` (for `openai`/empty) -> `DATJIT_LLM_API_KEY`.
pub fn resolve_api_key(req: &LlmRequest, normalized_provider: &str) -> Option<String> {
    resolve_api_key_with(
        req,
        normalized_provider,
        std::env::var("OPENAI_API_KEY").ok().as_deref(),
        std::env::var("DATJIT_LLM_API_KEY").ok().as_deref(),
    )
}

fn resolve_api_key_with(
    req: &LlmRequest,
    normalized_provider: &str,
    openai_env: Option<&str>,
    datjit_env: Option<&str>,
) -> Option<String> {
    if let Some(key) = req.api_key.as_deref().filter(|k| !k.is_empty()) {
        return Some(key.to_string());
    }
    if normalized_provider == "openai" || normalized_provider.is_empty() {
        if let Some(key) = openai_env.filter(|k| !k.is_empty()) {
            return Some(key.to_string());
        }
    }
    datjit_env.filter(|k| !k.is_empty()).map(String::from)
}

#[derive(Debug, Deserialize)]
struct OpenAiResponse {
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    #[serde(default)]
    message: Option<OpenAiMessage>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OllamaResponse {
    #[serde(default)]
    response: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_endpoints() {
        assert_eq!(
            default_openai_endpoint("openai"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            default_openai_endpoint("lmstudio"),
            "http://localhost:1234/v1"
        );
        assert_eq!(
            default_openai_endpoint("lm-studio"),
            "http://localhost:1234/v1"
        );
        assert_eq!(default_openai_endpoint("vllm"), "http://localhost:8000/v1");
    }

    #[test]
    fn test_validation_errors_without_network() {
        let provider = HttpLlmProvider::new();
        assert_eq!(provider.provider_name(), "http");

        let mut bad_provider = LlmRequest::new("hello");
        bad_provider.provider = Some("unknown-llm".into());
        bad_provider.model = Some("m".into());
        assert!(matches!(
            provider.complete(&bad_provider),
            Err(DatjitError::Generation(msg)) if msg.contains("unsupported llm provider")
        ));

        let mut missing_openai_model = LlmRequest::new("hello");
        missing_openai_model.provider = Some("openai".into());
        assert!(matches!(
            provider.complete(&missing_openai_model),
            Err(DatjitError::Generation(msg)) if msg.contains("model is required")
        ));

        let mut missing_ollama_model = LlmRequest::new("hello");
        missing_ollama_model.provider = Some("ollama".into());
        assert!(matches!(
            provider.complete(&missing_ollama_model),
            Err(DatjitError::Generation(msg)) if msg.contains("ollama model is required")
        ));

        for bad_temp in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut req = LlmRequest::new("hello");
            req.provider = Some("openai".into());
            req.model = Some("gpt-4o-mini".into());
            req.temperature = Some(bad_temp);
            assert!(matches!(
                provider.complete(&req),
                Err(DatjitError::Generation(msg)) if msg.contains("temperature must be finite")
            ));
        }
    }

    #[test]
    fn test_resolve_api_key_precedence() {
        // 1. Explicit request api_key always wins
        let mut req = LlmRequest::new("hi");
        req.api_key = Some("req-key".into());
        assert_eq!(
            resolve_api_key_with(&req, "openai", Some("openai-env"), Some("datjit-env")),
            Some("req-key".into())
        );

        // 2. For openai / empty, OPENAI_API_KEY beats DATJIT_LLM_API_KEY
        let bare = LlmRequest::new("hi");
        assert_eq!(
            resolve_api_key_with(&bare, "openai", Some("openai-env"), Some("datjit-env")),
            Some("openai-env".into())
        );
        assert_eq!(
            resolve_api_key_with(&bare, "", Some("openai-env"), Some("datjit-env")),
            Some("openai-env".into())
        );
        // Empty OPENAI_API_KEY falls through to DATJIT_LLM_API_KEY
        assert_eq!(
            resolve_api_key_with(&bare, "openai", Some(""), Some("datjit-env")),
            Some("datjit-env".into())
        );

        // 3. For non-openai providers (vllm, lmstudio), OPENAI_API_KEY is skipped; DATJIT_LLM_API_KEY is used
        assert_eq!(
            resolve_api_key_with(&bare, "vllm", Some("openai-env"), Some("datjit-env")),
            Some("datjit-env".into())
        );
        assert_eq!(
            resolve_api_key_with(&bare, "vllm", Some("openai-env"), None),
            None
        );
    }
}
