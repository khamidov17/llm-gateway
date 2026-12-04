//! Pricing table (TOML) and cost calculation.

use crate::types::Usage;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
pub struct Price {
    /// USD per one million input tokens.
    pub input_per_mtok: f64,
    /// USD per one million output tokens.
    pub output_per_mtok: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Pricing {
    #[serde(default)]
    pub models: HashMap<String, Price>,
}

impl Pricing {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => Ok(toml::from_str(&t)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(path = %path.display(), "pricing file not found; costs will be zero");
                Ok(Self::default())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Look up by `provider/model` first, then bare model name.
    pub fn price(&self, provider: &str, model: &str) -> Option<Price> {
        self.models
            .get(&format!("{provider}/{model}"))
            .or_else(|| self.models.get(model))
            .copied()
    }

    pub fn cost_usd(&self, provider: &str, model: &str, usage: Usage) -> f64 {
        self.price(provider, model)
            .map(|p| cost(p, usage))
            .unwrap_or(0.0)
    }
}

pub fn cost(p: Price, u: Usage) -> f64 {
    (u.prompt_tokens as f64 * p.input_per_mtok + u.completion_tokens as f64 * p.output_per_mtok)
        / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Pricing {
        toml::from_str(
            r#"
[models."gpt-4o-mini"]
input_per_mtok = 0.15
output_per_mtok = 0.60
[models."groq/llama"]
input_per_mtok = 0.05
output_per_mtok = 0.08
"#,
        )
        .unwrap()
    }

    #[test]
    fn computes_cost() {
        let c = table().cost_usd("openai", "gpt-4o-mini", Usage::new(1_000_000, 500_000));
        assert!((c - 0.45).abs() < 1e-9);
    }

    #[test]
    fn provider_specific_wins_and_unknown_is_zero() {
        let t = table();
        assert!(t.price("groq", "llama").is_some());
        assert!(t.price("other", "llama").is_none());
        assert_eq!(t.cost_usd("x", "unknown", Usage::new(10, 10)), 0.0);
    }
}
