//! Offline HTTP integration tests for `HttpLlmProvider` and `CachedLlmProvider`
//! using an in-process `std::net::TcpListener` mock server.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use datjit_core::error::DatjitError;
use datjit_core::ports::{LlmProvider, LlmRequest};
use datjit_llm::{CacheStats, CachedLlmProvider, HttpLlmProvider, MAX_RESPONSE_BYTES};

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

#[derive(Clone)]
struct MockResponse {
    status: u16,
    reason: &'static str,
    body: Vec<u8>,
}

impl MockResponse {
    fn ok_json(body: &str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            body: body.as_bytes().to_vec(),
        }
    }

    fn status(status: u16, reason: &'static str, body: &str) -> Self {
        Self {
            status,
            reason,
            body: body.as_bytes().to_vec(),
        }
    }
}

struct MockHttpServer {
    base_url: String,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttpServer {
    fn spawn(responses: Vec<MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);

        let handle = thread::spawn(move || {
            for resp in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let req = read_http_request(&mut stream);
                if let Ok(mut guard) = captured_clone.lock() {
                    guard.push(req);
                }
                let header = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.status,
                    resp.reason,
                    resp.body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&resp.body);
                let _ = stream.flush();
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            captured,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> CapturedRequest {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let _ = reader.read_line(&mut request_line);
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap_or(0);
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body_bytes);
    }

    CapturedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    }
}

#[test]
fn test_openai_compatible_request_and_response() {
    let server = MockHttpServer::spawn(vec![MockResponse::ok_json(
        r#"{"choices":[{"message":{"content":"  live openai text  "}}]}"#,
    )]);

    let mut req = LlmRequest::new("write a tagline");
    req.provider = Some("openai".into());
    req.endpoint = Some(format!("{}/v1/", server.base_url));
    req.model = Some("gpt-4o-mini".into());
    req.api_key = Some("sk-test-123".into());
    req.system_prompt = Some("be concise".into());
    req.temperature = Some(0.3);
    req.max_tokens = Some(42);
    req.json_mode = true;
    req.timeout_secs = Some(5);

    let got = HttpLlmProvider::new().complete(&req).unwrap();
    assert_eq!(got, "live openai text");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/v1/chat/completions");
    assert_eq!(
        reqs[0].headers.get("authorization").map(String::as_str),
        Some("Bearer sk-test-123")
    );

    let payload: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(payload["model"], "gpt-4o-mini");
    assert_eq!(payload["messages"][0]["role"], "system");
    assert_eq!(payload["messages"][0]["content"], "be concise");
    assert_eq!(payload["messages"][1]["role"], "user");
    assert_eq!(payload["messages"][1]["content"], "write a tagline");
    assert_eq!(payload["temperature"], 0.3);
    assert_eq!(payload["max_tokens"], 42);
    assert_eq!(payload["response_format"]["type"], "json_object");
}

#[test]
fn test_lmstudio_and_vllm_and_text_fallback() {
    let server = MockHttpServer::spawn(vec![
        MockResponse::ok_json(r#"{"choices":[{"text":"  lmstudio fallback  "}]}"#),
        MockResponse::ok_json(r#"{"choices":[{"message":{"content":"vllm answer"}}]}"#),
    ]);

    let provider = HttpLlmProvider::new();

    let mut lm_req = LlmRequest::new("hello lmstudio");
    lm_req.provider = Some("lm-studio".into());
    lm_req.endpoint = Some(format!("{}/v1", server.base_url));
    lm_req.model = Some("qwen2.5".into());
    assert_eq!(provider.complete(&lm_req).unwrap(), "lmstudio fallback");

    let mut vllm_req = LlmRequest::new("hello vllm");
    vllm_req.provider = Some("vllm".into());
    vllm_req.endpoint = Some(format!("{}/v1", server.base_url));
    vllm_req.model = Some("mistral".into());
    vllm_req.api_key = Some("vllm-token".into());
    assert_eq!(provider.complete(&vllm_req).unwrap(), "vllm answer");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].path, "/v1/chat/completions");
    assert_eq!(reqs[1].path, "/v1/chat/completions");
    assert_eq!(
        reqs[1].headers.get("authorization").map(String::as_str),
        Some("Bearer vllm-token")
    );
}

#[test]
fn test_ollama_request_and_response() {
    let server = MockHttpServer::spawn(vec![MockResponse::ok_json(
        r#"{"response":"  ollama answer  "}"#,
    )]);

    let mut req = LlmRequest::new("summarize");
    req.provider = Some("ollama".into());
    req.endpoint = Some(server.base_url.clone());
    req.model = Some("llama3.2".into());
    req.temperature = Some(0.2);

    let got = HttpLlmProvider::new().complete(&req).unwrap();
    assert_eq!(got, "ollama answer");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/api/generate");
    let payload: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(payload["model"], "llama3.2");
    assert_eq!(payload["prompt"], "summarize");
    assert_eq!(payload["stream"], false);
    assert_eq!(payload["options"]["temperature"], 0.2);
}

#[test]
fn test_error_responses() {
    let cases = [
        (
            "openai",
            MockResponse::ok_json(r#"{"choices":[]}"#),
            "no choices",
        ),
        (
            "openai",
            MockResponse::ok_json(r#"{"choices":[{"message":{"content":"   "},"text":" "}]}"#),
            "empty content",
        ),
        (
            "ollama",
            MockResponse::ok_json(r#"{"error":"model not found"}"#),
            "model not found",
        ),
        (
            "ollama",
            MockResponse::ok_json(r#"{"response":"  "}"#),
            "empty content",
        ),
        (
            "openai",
            MockResponse::status(502, "Bad Gateway", "upstream failed"),
            "502",
        ),
        (
            "openai",
            MockResponse::ok_json("not valid json{"),
            "decode llm response",
        ),
    ];

    let server = MockHttpServer::spawn(cases.iter().map(|(_, r, _)| r.clone()).collect());
    let provider = HttpLlmProvider::new();

    for (prov, _, expected_substr) in cases {
        let mut req = LlmRequest::new("test");
        req.provider = Some(prov.into());
        req.endpoint = Some(server.base_url.clone());
        req.model = Some("m".into());

        let err = provider.complete(&req).unwrap_err();
        assert!(
            matches!(err, DatjitError::Generation(ref msg) if msg.contains(expected_substr)),
            "expected Generation error containing {expected_substr:?}, got {err:?}"
        );
    }
}

#[test]
fn test_four_mib_response_cap() {
    let oversized = format!(
        r#"{{"choices":[{{"message":{{"content":"{}"}}}}]}}"#,
        "a".repeat(MAX_RESPONSE_BYTES + 128)
    );
    let server = MockHttpServer::spawn(vec![MockResponse {
        status: 200,
        reason: "OK",
        body: oversized.into_bytes(),
    }]);

    let mut req = LlmRequest::new("huge");
    req.provider = Some("openai".into());
    req.endpoint = Some(server.base_url.clone());
    req.model = Some("m".into());

    let err = HttpLlmProvider::new().complete(&req).unwrap_err();
    assert!(
        matches!(err, DatjitError::Generation(ref msg) if msg.contains("byte limit")),
        "expected byte limit error, got {err:?}"
    );
}

#[test]
fn test_cached_http_provider_only_hits_server_once() {
    // Only queue ONE response — if the second call hits the server, it fails.
    let server = MockHttpServer::spawn(vec![MockResponse::ok_json(
        r#"{"choices":[{"message":{"content":"cached reply"}}]}"#,
    )]);

    let provider = CachedLlmProvider::new(HttpLlmProvider::new());
    let mut req = LlmRequest::new("cache me");
    req.provider = Some("openai".into());
    req.endpoint = Some(server.base_url.clone());
    req.model = Some("gpt-test".into());

    assert_eq!(provider.complete(&req).unwrap(), "cached reply");
    assert_eq!(provider.complete(&req).unwrap(), "cached reply");
    assert_eq!(
        provider.stats(),
        CacheStats {
            hits: 1,
            misses: 1,
            entries: 1,
        }
    );
    assert_eq!(server.requests().len(), 1);
}
