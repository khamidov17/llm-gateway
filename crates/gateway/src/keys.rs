//! Virtual API key model (authentication lives in `auth`, persistence in `store`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectionMode {
    #[default]
    Off,
    Flag,
    Block,
}

impl InjectionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Flag => "flag",
            Self::Block => "block",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "flag" => Self::Flag,
            "block" => Self::Block,
            _ => Self::Off,
        }
    }
}

/// A virtual key as seen by the request pipeline (never contains the secret).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualKey {
    pub id: String,
    pub name: String,
    pub team: Option<String>,
    /// Empty means every model is allowed.
    pub allowed_models: Vec<String>,
    pub rpm: Option<u64>,
    pub tpm: Option<u64>,
    pub monthly_budget_usd: Option<f64>,
    pub max_tokens: Option<u64>,
    pub semantic_cache: bool,
    pub redact_upstream: bool,
    pub injection_mode: InjectionMode,
    pub created_at: i64,
}

impl VirtualKey {
    pub fn model_allowed(&self, model: &str) -> bool {
        self.allowed_models.is_empty() || self.allowed_models.iter().any(|m| m == model || m == "*")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(allowed: &[&str]) -> VirtualKey {
        VirtualKey {
            id: "k".into(),
            name: "n".into(),
            team: None,
            allowed_models: allowed.iter().map(|s| s.to_string()).collect(),
            rpm: None,
            tpm: None,
            monthly_budget_usd: None,
            max_tokens: None,
            semantic_cache: false,
            redact_upstream: false,
            injection_mode: InjectionMode::Off,
            created_at: 0,
        }
    }

    #[test]
    fn allowed_models() {
        assert!(key(&[]).model_allowed("x"));
        assert!(key(&["a"]).model_allowed("a"));
        assert!(!key(&["a"]).model_allowed("b"));
        assert!(key(&["*"]).model_allowed("b"));
    }
}
