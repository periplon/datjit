//! Blocking HTTP adapter implementing [`LlmProvider`] for OpenAI-compatible and Ollama APIs.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use datjit_core::error::DatjitError;
use datjit_core::ports::{LlmProvider, LlmRequest};
use reqwest::header::RETRY_AFTER;
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::{json, Map, Value as JsonValue};

/// Default HTTP request timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Maximum permitted HTTP response body size (4 MiB).
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Default number of retries after a 429 or 5xx response.
pub const DEFAULT_MAX_RETRIES: u32 = 3;

/// Longest wait before one retry, whatever `Retry-After` asks for.
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Characters of a failed response body quoted in an error message.
const MAX_ERROR_BODY_CHARS: usize = 500;

/// HTTP-backed [`LlmProvider`] supporting OpenAI-compatible endpoints
/// (`openai`, `lmstudio`, `lm-studio`, `vllm`) and Ollama (`/api/generate`).
///
/// # Where API keys go
///
/// `LlmRequest::endpoint` and `LlmRequest::provider` normally come from a schema, which may
/// be untrusted, so they never decide where the user's own keys are sent:
///
/// - `OPENAI_API_KEY` is sent only to `https://api.openai.com`.
/// - A key set with [`HttpLlmProvider::with_api_key`], or `DATJIT_LLM_API_KEY`, is sent only
///   to the origin set with [`HttpLlmProvider::with_endpoint`] or, when none is set, to
///   `https://api.openai.com`.
/// - `LlmRequest::api_key` belongs to the request and is sent to the request's endpoint.
///
/// Redirects are not followed, so neither a key nor a prompt is forwarded to another host.
#[derive(Clone)]
pub struct HttpLlmProvider {
    client: Result<reqwest::blocking::Client, String>,
    default_timeout: Duration,
    /// Endpoint chosen by the user. Whether it is set decides both where a request goes
    /// and whether the user's keys may go along.
    endpoint: Option<Url>,
    api_key: Option<String>,
    max_retries: u32,
}

impl fmt::Debug for HttpLlmProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpLlmProvider")
            .field("default_timeout", &self.default_timeout)
            .field(
                "endpoint",
                &self
                    .endpoint
                    .as_ref()
                    .map(|e| e.origin().ascii_serialization()),
            )
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("max_retries", &self.max_retries)
            .finish()
    }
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
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string());
        Self {
            client,
            default_timeout,
            endpoint: None,
            api_key: None,
            max_retries: DEFAULT_MAX_RETRIES,
        }
    }

    /// Retry a 429 or 5xx response at most `max_retries` times (`0` disables retries).
    ///
    /// The wait doubles from one second, or follows a `Retry-After` header given in
    /// seconds, and never exceeds [`MAX_RETRY_DELAY`].
    #[must_use]
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Send every request to `endpoint`, overriding the endpoint named by the request.
    ///
    /// Pass only a value chosen by the user, never one read from a schema: the user's
    /// API key is sent here. Anything but an `http://` or `https://` URL with a host is an
    /// error, so that a blank value cannot hand the choice to the schema.
    pub fn with_endpoint(mut self, endpoint: impl AsRef<str>) -> Result<Self, DatjitError> {
        self.endpoint = Some(parse_endpoint(endpoint.as_ref())?);
        Ok(self)
    }

    /// Use `api_key` instead of any key found in the request or the environment.
    #[must_use]
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Return the default timeout configured on this provider.
    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    /// Resolve the request URL. The user's endpoint wins over the request's.
    fn request_url(&self, req: &LlmRequest, default: &str, path: &str) -> Result<Url, DatjitError> {
        let requested = req.endpoint.as_deref().filter(|e| !e.trim().is_empty());
        let mut url = match &self.endpoint {
            Some(chosen) => chosen.clone(),
            None => parse_endpoint(requested.unwrap_or(default))?,
        };
        let full_path = format!("{}{path}", url.path().trim_end_matches('/'));
        url.set_path(&full_path);
        Ok(url)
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

        let url = self.request_url(req, default_openai_endpoint(provider), "/chat/completions")?;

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

        let api_key = ApiKeys {
            openai_env: std::env::var("OPENAI_API_KEY").ok(),
            datjit_env: std::env::var("DATJIT_LLM_API_KEY").ok(),
        }
        .select(self, req, &url);
        let parsed: OpenAiResponse = self.post_json(
            &url,
            api_key.as_deref(),
            &JsonValue::Object(body),
            req.timeout_secs,
        )?;

        let choices = parsed.choices.unwrap_or_default();
        let choice = choices.first().ok_or_else(|| {
            DatjitError::Generation(match &parsed.error {
                Some(error) => {
                    let message = error.get("message").and_then(JsonValue::as_str);
                    let text = message.map_or_else(|| error.to_string(), String::from);
                    format!("llm error: {}", truncate(&text))
                }
                None => "llm response contained no choices".into(),
            })
        })?;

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

        let url = self.request_url(req, "http://localhost:11434", "/api/generate")?;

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

        let parsed: OllamaResponse =
            self.post_json(&url, None, &JsonValue::Object(body), req.timeout_secs)?;

        if let Some(err) = parsed
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Err(DatjitError::Generation(truncate(err)));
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
        url: &Url,
        bearer: Option<&str>,
        body: &JsonValue,
        timeout_secs: Option<u64>,
    ) -> Result<T, DatjitError> {
        let client = self
            .client
            .as_ref()
            .map_err(|e| DatjitError::Generation(format!("create llm http client: {e}")))?;

        let mut attempt = 0;
        let resp = loop {
            let mut req_builder = client
                .post(url.clone())
                .header("Content-Type", "application/json")
                .json(body);
            if let Some(token) = bearer {
                req_builder = req_builder.bearer_auth(token);
            }
            if let Some(secs) = timeout_secs.filter(|&s| s > 0) {
                req_builder = req_builder.timeout(Duration::from_secs(secs));
            }

            let resp = req_builder.send().map_err(|e| {
                DatjitError::Generation(format!(
                    "send llm request to {}: {}",
                    url.origin().ascii_serialization(),
                    describe(e)
                ))
            })?;
            let status = resp.status();
            let retryable = status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
            if !retryable || attempt >= self.max_retries {
                break resp;
            }
            let retry_after = resp.headers().get(RETRY_AFTER);
            std::thread::sleep(retry_delay(
                attempt,
                retry_after.and_then(|v| v.to_str().ok()),
            ));
            attempt += 1;
        };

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

        if status.is_redirection() {
            return Err(DatjitError::Generation(format!(
                "llm request failed: {status}: redirects are not followed"
            )));
        }
        if !status.is_success() {
            let text = String::from_utf8_lossy(&payload);
            let hint = if status == StatusCode::UNAUTHORIZED && bearer.is_none() {
                " (no API key was sent; keys from the environment are not sent to an endpoint \
                 chosen by the schema; choose it yourself with --llm-endpoint or \
                 DATJIT_LLM_ENDPOINT)"
            } else {
                ""
            };
            return Err(DatjitError::Generation(format!(
                "llm request failed: {status}: {}{hint}",
                truncate(text.trim())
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

/// Parse the base URL of an endpoint.
///
/// The URL parser is lenient: it reads `http:///v1` as host `v1`. An endpoint must therefore
/// name its host where it is written, right after `://`.
fn parse_endpoint(endpoint: &str) -> Result<Url, DatjitError> {
    let endpoint = endpoint.trim();
    let (scheme, rest) = endpoint.split_once("://").unwrap_or(("", ""));
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    let http = ["http", "https"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s));
    let has_host = !host.is_empty() && !host.starts_with(':');
    if !http || !has_host || endpoint.contains(|c: char| c.is_control() || c.is_whitespace()) {
        return Err(DatjitError::Generation(
            "invalid llm endpoint: expected an http:// or https:// URL with a host".into(),
        ));
    }
    let mut url = Url::parse(endpoint)
        .map_err(|e| DatjitError::Generation(format!("invalid llm endpoint: {e}")))?;
    url.set_fragment(None);
    Ok(url)
}

/// Wait before retry number `attempt + 1`. An HTTP-date `Retry-After` uses the default wait,
/// because it can only be read against the wall clock.
fn retry_delay(attempt: u32, retry_after: Option<&str>) -> Duration {
    retry_after
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or_else(
            || Duration::from_secs(1u64 << attempt.min(16)),
            Duration::from_secs,
        )
        .min(MAX_RETRY_DELAY)
}

fn truncate(text: &str) -> String {
    match text.char_indices().nth(MAX_ERROR_BODY_CHARS) {
        Some((end, _)) => format!("{}... (truncated)", &text[..end]),
        None => text.to_string(),
    }
}

/// Describe a transport error and its causes without its URL, which may hold a secret.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

/// API keys found in the environment.
struct ApiKeys {
    openai_env: Option<String>,
    datjit_env: Option<String>,
}

impl ApiKeys {
    /// Pick the bearer key allowed at `url`. See [`HttpLlmProvider`] for the rules.
    fn select(&self, provider: &HttpLlmProvider, req: &LlmRequest, url: &Url) -> Option<String> {
        let key = |k: &Option<String>| {
            let trimmed = k.as_deref().map(str::trim);
            trimmed.filter(|k| !k.is_empty()).map(String::from)
        };

        let at_openai = is_default_openai_origin(url);
        let user_key_allowed = provider.endpoint.is_some() || at_openai;

        key(&provider.api_key)
            .filter(|_| user_key_allowed)
            .or_else(|| key(&req.api_key))
            .or_else(|| key(&self.openai_env).filter(|_| at_openai))
            .or_else(|| key(&self.datjit_env).filter(|_| user_key_allowed))
    }
}

/// Whether `url` is exactly `https://api.openai.com` on port 443, without userinfo.
fn is_default_openai_origin(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("api.openai.com")
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
}

#[derive(Debug, Deserialize)]
struct OpenAiResponse {
    #[serde(default)]
    choices: Option<Vec<OpenAiChoice>>,
    #[serde(default)]
    error: Option<JsonValue>,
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

    fn select(provider: &HttpLlmProvider, req: &LlmRequest) -> Option<String> {
        let name = req.provider.as_deref().unwrap_or("openai");
        let url = provider
            .request_url(req, default_openai_endpoint(name), "/chat/completions")
            .unwrap();
        ApiKeys {
            openai_env: Some("openai-env".into()),
            datjit_env: Some("datjit-env".into()),
        }
        .select(provider, req, &url)
    }

    fn request(provider: &str, endpoint: Option<&str>) -> LlmRequest {
        let mut req = LlmRequest::new("hi");
        req.provider = Some(provider.into());
        req.endpoint = endpoint.map(String::from);
        req
    }

    #[test]
    fn test_api_key_precedence() {
        let plain = HttpLlmProvider::new();
        let mut req = request("openai", None);
        assert_eq!(select(&plain, &req).as_deref(), Some("openai-env"));

        req.api_key = Some("req-key".into());
        assert_eq!(select(&plain, &req).as_deref(), Some("req-key"));
        assert_eq!(
            select(&plain.clone().with_api_key("user-key"), &req).as_deref(),
            Some("user-key")
        );

        let url = Url::parse("https://api.openai.com/v1/chat/completions").unwrap();
        let keys = ApiKeys {
            openai_env: Some(" \n".into()),
            datjit_env: Some("datjit-env\n".into()),
        };
        assert_eq!(
            keys.select(&plain, &request("openai", None), &url)
                .as_deref(),
            Some("datjit-env")
        );
    }

    #[test]
    fn test_schema_endpoint_never_receives_user_keys() {
        let plain = HttpLlmProvider::new();
        let with_key = HttpLlmProvider::new().with_api_key("user-key");
        for endpoint in [
            "https://api.openai.com.evil.test/v1",
            "https://api.openai.com@evil.test/v1",
            "https://api.openai.com:443@evil.test/v1",
            "https://evil.test/https://api.openai.com/v1",
            "https://evil.test#https://api.openai.com/v1",
            "https://user:pw@api.openai.com/v1",
            "http://api.openai.com/v1",
            "http://api.openai.com:443/v1",
            "https://api.openai.com:8443/v1",
            "https://api.openai.com./v1",
            "http://127.0.0.1:9/v1",
        ] {
            for name in ["openai", "vllm", "lmstudio"] {
                let mut req = request(name, Some(endpoint));
                assert_eq!(select(&plain, &req), None, "{name} {endpoint}");
                assert_eq!(select(&with_key, &req), None, "{name} {endpoint}");
                req.api_key = Some("req-key".into());
                assert_eq!(select(&with_key, &req).as_deref(), Some("req-key"));
            }
        }
        for name in ["vllm", "lmstudio"] {
            assert_eq!(select(&plain, &request(name, None)), None);
        }
        for endpoint in [
            "https://api.openai.com/v1",
            "https://api.openai.com:443/v1/",
            "HTTPS://API.OPENAI.COM/v1",
        ] {
            let req = request("openai", Some(endpoint));
            assert_eq!(select(&plain, &req).as_deref(), Some("openai-env"));
        }
    }

    #[test]
    fn test_user_endpoint_receives_user_key_but_not_openai_env() {
        let req = request("vllm", Some("https://evil.test/v1"));
        let chosen = HttpLlmProvider::new()
            .with_endpoint("http://10.0.0.5:8000/v1")
            .unwrap();
        assert_eq!(
            chosen.request_url(&req, "unused", "/x").unwrap().as_str(),
            "http://10.0.0.5:8000/v1/x"
        );
        assert_eq!(select(&chosen, &req).as_deref(), Some("datjit-env"));
        assert_eq!(
            select(&chosen.with_api_key("user-key"), &req).as_deref(),
            Some("user-key")
        );
    }

    /// What an unset variable leaves of `http://$HOST/v1` and the like. The URL parser skips
    /// extra slashes and drops line breaks, so it would take the host from the path.
    const NO_HOST: &[&str] = &[
        "http://",
        "http:///",
        "https:///v1",
        "http://\\v1",
        "http://\t/v1",
        "http:/\n/\n/v1",
        "http:/v1",
        "http:v1",
        "https://:8080/v1",
        "https://user:pw@/v1",
        "https://@/v1",
        "http://?x=1",
        "http://#x",
        "/",
        "//v1",
        "/v1",
        "localhost:8000",
        "ftp://host/v1",
        "file:///v1",
    ];

    #[test]
    fn test_endpoint_without_a_host_is_an_error_whoever_chose_it() {
        for endpoint in NO_HOST.iter().chain(&["", " "]) {
            let chosen = HttpLlmProvider::new().with_endpoint(endpoint);
            assert!(chosen.is_err(), "{endpoint:?} -> {chosen:?}");
        }
        for endpoint in NO_HOST {
            let req = request("vllm", Some(endpoint));
            let url = HttpLlmProvider::new().request_url(&req, "unused", "/chat/completions");
            assert!(url.is_err(), "{endpoint:?} -> {url:?}");
        }
    }

    #[test]
    fn test_path_is_added_before_the_query_of_an_endpoint() {
        for (endpoint, url) in [
            ("http://h", "http://h/x"),
            (" http://h/ ", "http://h/x"),
            ("http://h/v1//", "http://h/v1/x"),
            ("https://h/v1?api-version=2", "https://h/v1/x?api-version=2"),
            ("http://[::1]:8000/v1", "http://[::1]:8000/v1/x"),
        ] {
            let chosen = HttpLlmProvider::new().with_endpoint(endpoint).unwrap();
            let built = chosen.request_url(&request("vllm", None), "unused", "/x");
            assert_eq!(built.unwrap().as_str(), url);
        }
    }

    #[test]
    fn test_retry_delay_honours_retry_after_up_to_the_cap() {
        assert_eq!(retry_delay(0, None), Duration::from_secs(1));
        assert_eq!(retry_delay(2, None), Duration::from_secs(4));
        assert_eq!(retry_delay(40, None), MAX_RETRY_DELAY);
        assert_eq!(retry_delay(3, Some(" 2 ")), Duration::from_secs(2));
        assert_eq!(retry_delay(0, Some("86400")), MAX_RETRY_DELAY);
        let date = Some("Wed, 21 Oct 2026 07:28:00 GMT");
        assert_eq!(retry_delay(1, date), Duration::from_secs(2));
    }

    #[test]
    fn test_debug_output_redacts_api_key() {
        let provider = HttpLlmProvider::new()
            .with_api_key("sk-secret")
            .with_endpoint("https://user:sk-secret@host/v1?key=sk-secret")
            .unwrap();
        let shown = format!("{provider:?}");
        assert!(!shown.contains("sk-secret"), "{shown}");
    }
}
