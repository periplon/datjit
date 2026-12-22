//! Deterministic offline LLM stub and live `LlmProvider` adapter integration.

use rand::Rng;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{Decorator, LlmOverrides};
use datjit_core::model::document::LlmConfig;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::ports::corpus::CorpusProvider;
use datjit_core::ports::llm::{LlmProvider, LlmRequest};
use datjit_core::types::{PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::field_gen::room_for;
use crate::rng::SeededRng;

const FALLBACK_LOREM: [&str; 4] = [
    "Lorem ipsum dolor sit amet, consectetur adipiscing elit.",
    "Suspendisse iaculis blandit nibh, vitae posuere urna aliquet vitae.",
    "Vivamus ac massa at arcu tempor facilisis eu non lacus.",
    "Aliquam tincidunt, ligula eget fermentum cursus, mi felis eleifend neque.",
];

/// Return the first entity-level `@llm(...)` decorator from `entity.meta`, if present.
pub fn find_entity_llm(entity: &Entity) -> Option<(&str, &LlmOverrides)> {
    entity.meta.iter().find_map(|d| match d {
        Decorator::Llm { prompt, overrides } => Some((prompt.as_str(), overrides)),
        _ => None,
    })
}

/// Report whether `field` should inherit an entity-level `_meta: "@llm(...)"` decorator.
///
/// Only bare `string` fields with no competing value-producing decorator
/// (`@llm`, `@llm_values`, `@pattern`, `@values`, `@derived`, `@primary`/`@id`,
/// `@auto`, `@default_chain`, `@compute`), non-reference types, and non-discriminator
/// fields inherit entity-level `@llm`.
pub fn should_inherit_entity_llm(field: &Field) -> bool {
    if field.discriminator_for.is_some() {
        return false;
    }
    if !matches!(
        field.type_expr,
        TypeExpr::Primitive(PrimitiveType::String(_))
    ) {
        return false;
    }
    !field.decorators.iter().any(|d| {
        matches!(
            d,
            Decorator::Llm { .. }
                | Decorator::LlmValues { .. }
                | Decorator::Pattern(_)
                | Decorator::Values(_)
                | Decorator::Derived(_)
                | Decorator::Primary
                | Decorator::Id
                | Decorator::Auto
                | Decorator::DefaultChain { .. }
                | Decorator::Compute(_)
        )
    })
}

/// Merge document-level `generation.llm` configuration and per-decorator overrides
/// into an [`LlmRequest`].
pub fn build_llm_request(
    prompt: &str,
    config: Option<&LlmConfig>,
    overrides: &LlmOverrides,
) -> Result<LlmRequest, DatjitError> {
    if prompt.trim().is_empty() {
        return Err(DatjitError::validation("@llm prompt is required"));
    }
    let mut req = LlmRequest::new(prompt);
    if let Some(cfg) = config {
        req.provider = cfg.provider.clone();
        req.endpoint = cfg.endpoint.clone();
        req.api_key = cfg.api_key.clone();
        req.model = cfg.model.clone();
        req.temperature = cfg.temperature;
        req.max_tokens = cfg.max_tokens;
        req.timeout_secs = cfg.timeout_secs;
    }
    if let Some(model) = &overrides.model {
        req.model = Some(model.clone());
    }
    if let Some(temperature) = overrides.temperature {
        req.temperature = Some(temperature);
    }
    if let Some(max_tokens) = overrides.max_tokens {
        req.max_tokens = Some(max_tokens);
    }
    Ok(req)
}

/// Shared execution environment for `@llm` and `@llm_values` generation.
pub struct LlmExecContext<'a> {
    pub config: Option<&'a LlmConfig>,
    pub provider: Option<&'a dyn LlmProvider>,
    pub corpus: Option<&'a dyn CorpusProvider>,
    pub locale: &'a str,
    pub rng: &'a SeededRng,
}

/// Generate a single string for `@llm(prompt, ...)` using a live [`LlmProvider`] when
/// configured, or the deterministic offline corpus/lorem stub otherwise.
pub fn generate_llm_value(
    prompt: &str,
    overrides: &LlmOverrides,
    exec: &LlmExecContext<'_>,
) -> Result<String, DatjitError> {
    if let Some(llm) = exec.provider {
        let req = build_llm_request(prompt, exec.config, overrides)?;
        let text = llm.complete(&req)?;
        if text.trim().is_empty() {
            return Err(DatjitError::Generation(
                "llm provider returned empty content".into(),
            ));
        }
        return Ok(text);
    }

    let mut sub = exec.rng.substream(&format!("llm:{prompt}"));
    sample_llm_sentence(exec.corpus, exec.locale, &mut sub)
}

/// Generate `count` candidate strings for `@llm_values(count, prompt, ...)` using a live
/// [`LlmProvider`] when configured, or the deterministic offline stub otherwise.
///
/// The offline pool depends only on `exec.rng` and `prompt`: pass a stream that belongs to
/// the field, not to the row, so that all rows pick from the same pool.
pub fn generate_llm_values(
    count: usize,
    prompt: &str,
    overrides: &LlmOverrides,
    exec: &LlmExecContext<'_>,
) -> Result<Vec<String>, DatjitError> {
    let n = count.max(1);
    let mut out = room_for(n).map_err(DatjitError::Generation)?;

    if let Some(llm) = exec.provider {
        for i in 0..n {
            let item_prompt = format!("{prompt}\nReturn option {} of {n}.", i + 1);
            let req = build_llm_request(&item_prompt, exec.config, overrides)?;
            let text = llm.complete(&req)?;
            if text.trim().is_empty() {
                return Err(DatjitError::Generation(
                    "llm provider returned empty content".into(),
                ));
            }
            out.push(text);
        }
        return Ok(out);
    }

    let base = exec.rng.substream(&format!("llm_values:{prompt}"));
    for i in 0..n {
        let mut item_rng = base.substream(&format!("item:{i}"));
        out.push(sample_llm_sentence(
            exec.corpus,
            exec.locale,
            &mut item_rng,
        )?);
    }
    Ok(out)
}

/// Sample a single sentence from the corpus `"text.sentences"` key, falling back
/// to the 4-sentence built-in lorem pool when unavailable.
fn sample_llm_sentence(
    corpus: Option<&dyn CorpusProvider>,
    locale: &str,
    rng: &mut SeededRng,
) -> Result<String, DatjitError> {
    if let Some(c) = corpus {
        if let Some(Value::String(s)) = c.sample_key_for_locale("text.sentences", locale, rng)? {
            if !s.is_empty() {
                return Ok(s);
            }
        }
    }
    let idx = rng.gen_range(0..FALLBACK_LOREM.len());
    Ok(FALLBACK_LOREM[idx].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingLlm {
        requests: Mutex<Vec<LlmRequest>>,
    }

    impl RecordingLlm {
        fn new() -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl LlmProvider for RecordingLlm {
        fn complete(&self, request: &LlmRequest) -> Result<String, DatjitError> {
            let idx = {
                let mut guard = self.requests.lock().unwrap();
                guard.push(request.clone());
                guard.len()
            };
            Ok(format!("mock-response-{idx}"))
        }

        fn provider_name(&self) -> &str {
            "recording-mock"
        }
    }

    #[test]
    fn test_offline_stub_deterministic_and_prompt_separated() {
        let rng = SeededRng::new(42);
        let exec = LlmExecContext {
            config: None,
            provider: None,
            corpus: None,
            locale: "en-US",
            rng: &rng,
        };
        let a1 = generate_llm_value("Write a bio", &LlmOverrides::default(), &exec).unwrap();
        let a2 = generate_llm_value("Write a bio", &LlmOverrides::default(), &exec).unwrap();
        assert_eq!(a1, a2);
        assert!(FALLBACK_LOREM.contains(&a1.as_str()));

        let vals =
            generate_llm_values(4, "Pick a tagline", &LlmOverrides::default(), &exec).unwrap();
        assert_eq!(vals.len(), 4);
        assert!(vals.iter().all(|v| FALLBACK_LOREM.contains(&v.as_str())));
    }

    #[test]
    fn test_live_provider_merges_config_and_overrides() {
        let provider = RecordingLlm::new();
        let cfg = LlmConfig {
            model: Some("llama3".into()),
            temperature: Some(0.7),
            max_tokens: Some(128),
            ..Default::default()
        };
        let overrides = LlmOverrides {
            model: None,
            temperature: Some(1.2),
            max_tokens: Some(64),
        };
        let rng = SeededRng::new(1);
        let exec = LlmExecContext {
            config: Some(&cfg),
            provider: Some(&provider),
            corpus: None,
            locale: "en-US",
            rng: &rng,
        };
        let text = generate_llm_value("Write a tagline", &overrides, &exec).unwrap();
        assert_eq!(text, "mock-response-1");

        let reqs = provider.requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].prompt, "Write a tagline");
        assert_eq!(reqs[0].model.as_deref(), Some("llama3"));
        assert_eq!(reqs[0].temperature, Some(1.2));
        assert_eq!(reqs[0].max_tokens, Some(64));
    }

    #[test]
    fn test_should_inherit_entity_llm() {
        let bare = Field::new("bio", TypeExpr::Primitive(PrimitiveType::String(None)));
        assert!(should_inherit_entity_llm(&bare));

        let patterned = Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None)))
            .with_decorators(vec![Decorator::Pattern(
                datjit_core::model::decorator::PatternKind::Template("X-{000}".into()),
            )]);
        assert!(!should_inherit_entity_llm(&patterned));

        let int_field = Field::new("age", TypeExpr::Primitive(PrimitiveType::Int(None)));
        assert!(!should_inherit_entity_llm(&int_field));

        let ref_field = Field::new(
            "owner",
            TypeExpr::Reference(datjit_core::types::ReferenceType::BelongsTo {
                target: "User".into(),
                target_field: None,
                optional: false,
            }),
        );
        assert!(!should_inherit_entity_llm(&ref_field));
    }
}
