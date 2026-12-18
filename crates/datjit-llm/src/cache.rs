//! Thread-safe caching decorator for [`LlmProvider`] implementations (OCP).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

use datjit_core::error::DatjitError;
use datjit_core::ports::{LlmProvider, LlmRequest};

/// Cache hit/miss statistics reported by [`CachedLlmProvider::stats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    provider: Option<String>,
    endpoint: Option<String>,
    model: Option<String>,
    system_prompt: Option<String>,
    prompt: String,
    temperature_bits: Option<u64>,
    max_tokens: Option<usize>,
    json_mode: bool,
}

impl From<&LlmRequest> for CacheKey {
    fn from(req: &LlmRequest) -> Self {
        let temperature_bits = req.temperature.map(|t| {
            // Canonicalize NaN payloads and -0.0 -> +0.0 so equivalent temperatures share cache entries.
            if t.is_nan() {
                f64::NAN.to_bits()
            } else if t == 0.0 {
                0.0_f64.to_bits()
            } else {
                t.to_bits()
            }
        });
        Self {
            provider: req.provider.clone(),
            endpoint: req.endpoint.clone(),
            model: req.model.clone(),
            system_prompt: req.system_prompt.clone(),
            prompt: req.prompt.clone(),
            temperature_bits,
            max_tokens: req.max_tokens,
            json_mode: req.json_mode,
        }
    }
}

/// Caching decorator wrapping any [`LlmProvider`] behind a [`RwLock`]-protected map.
///
/// Successful completions are cached by normalized request parameters (excluding
/// `api_key` and `timeout_secs`). Errors are never cached.
#[derive(Debug)]
pub struct CachedLlmProvider<P: LlmProvider> {
    inner: P,
    cache: RwLock<HashMap<CacheKey, String>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl<P: LlmProvider> CachedLlmProvider<P> {
    /// Wrap `inner` with an empty in-memory completion cache.
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            cache: RwLock::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Access the wrapped provider.
    pub fn inner(&self) -> &P {
        &self.inner
    }

    /// Return current hit/miss and entry count statistics.
    pub fn stats(&self) -> CacheStats {
        let entries = self.cache.read().map(|g| g.len()).unwrap_or(0);
        CacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            entries,
        }
    }

    /// Clear all cached entries (does not reset historical hit/miss counters).
    pub fn clear(&self) {
        if let Ok(mut guard) = self.cache.write() {
            guard.clear();
        }
    }
}

impl<P: LlmProvider> LlmProvider for CachedLlmProvider<P> {
    fn complete(&self, request: &LlmRequest) -> Result<String, DatjitError> {
        let key = CacheKey::from(request);
        if let Ok(guard) = self.cache.read() {
            if let Some(cached) = guard.get(&key) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(cached.clone());
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let result = self.inner.complete(request)?;

        if let Ok(mut guard) = self.cache.write() {
            guard.insert(key, result.clone());
        }
        Ok(result)
    }

    fn provider_name(&self) -> &str {
        self.inner.provider_name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct CountingProvider {
        calls: AtomicUsize,
        fail: bool,
    }

    impl LlmProvider for CountingProvider {
        fn complete(&self, request: &LlmRequest) -> Result<String, DatjitError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail {
                return Err(DatjitError::Generation(format!("fail #{n}")));
            }
            Ok(format!("resp-{n}:{}", request.prompt))
        }

        fn provider_name(&self) -> &str {
            "counting"
        }
    }

    #[test]
    fn test_cache_hit_miss_and_key_separation() {
        let cached = CachedLlmProvider::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail: false,
        });
        assert_eq!(cached.provider_name(), "counting");

        let mut req1 = LlmRequest::new("hello");
        req1.model = Some("m1".into());
        req1.temperature = Some(0.5);

        let a = cached.complete(&req1).unwrap();
        let b = cached.complete(&req1).unwrap();
        assert_eq!(a, "resp-1:hello");
        assert_eq!(b, "resp-1:hello");
        assert_eq!(
            cached.stats(),
            CacheStats {
                hits: 1,
                misses: 1,
                entries: 1,
            }
        );

        // Changing api_key or timeout_secs should still hit cache.
        let mut req_same = req1.clone();
        req_same.api_key = Some("different-key".into());
        req_same.timeout_secs = Some(5);
        assert_eq!(cached.complete(&req_same).unwrap(), "resp-1:hello");
        assert_eq!(cached.stats().hits, 2);

        // Changing temperature misses cache.
        let mut req2 = req1.clone();
        req2.temperature = Some(0.9);
        assert_eq!(cached.complete(&req2).unwrap(), "resp-2:hello");
        assert_eq!(cached.stats().misses, 2);
        assert_eq!(cached.stats().entries, 2);

        // Clearing cache causes a fresh call on next request.
        cached.clear();
        assert_eq!(cached.stats().entries, 0);
        assert_eq!(cached.complete(&req1).unwrap(), "resp-3:hello");
    }

    #[test]
    fn test_cache_canonicalizes_signed_zero_and_nan_temperatures() {
        let cached = CachedLlmProvider::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail: false,
        });

        let mut pos_zero = LlmRequest::new("zero");
        pos_zero.temperature = Some(0.0);
        let mut neg_zero = LlmRequest::new("zero");
        neg_zero.temperature = Some(-0.0);

        let r1 = cached.complete(&pos_zero).unwrap();
        let r2 = cached.complete(&neg_zero).unwrap();
        assert_eq!(r1, r2);
        assert_eq!(cached.stats().hits, 1);
        assert_eq!(cached.stats().misses, 1);

        let mut nan1 = LlmRequest::new("nan");
        nan1.temperature = Some(f64::NAN);
        let mut nan2 = LlmRequest::new("nan");
        nan2.temperature = Some(f64::from_bits(0x7ff8_0000_0000_0042));

        let n1 = cached.complete(&nan1).unwrap();
        let n2 = cached.complete(&nan2).unwrap();
        assert_eq!(n1, n2);
        assert_eq!(cached.stats().hits, 2);
        assert_eq!(cached.stats().misses, 2);
    }

    #[test]
    fn test_cache_does_not_cache_errors() {
        let cached = CachedLlmProvider::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail: true,
        });
        let req = LlmRequest::new("boom");
        let err1 = cached.complete(&req).unwrap_err();
        let err2 = cached.complete(&req).unwrap_err();
        assert!(err1.to_string().contains("fail #1"));
        assert!(err2.to_string().contains("fail #2"));
        assert_eq!(
            cached.stats(),
            CacheStats {
                hits: 0,
                misses: 2,
                entries: 0,
            }
        );
    }
}
