//! HTTP-backed LLM provider adapters and caching decorator for `datjit`.
//!
//! Implements [`datjit_core::ports::LlmProvider`] for OpenAI-compatible endpoints
//! (`openai`, `lmstudio`, `vllm`) and Ollama's native `/api/generate` endpoint,
//! plus a thread-safe [`CachedLlmProvider`] decorator.

pub mod cache;
pub mod http;

pub use cache::{CacheStats, CachedLlmProvider};
pub use http::{
    HttpLlmProvider, DEFAULT_MAX_RETRIES, DEFAULT_TIMEOUT_SECS, MAX_RESPONSE_BYTES, MAX_RETRY_DELAY,
};
