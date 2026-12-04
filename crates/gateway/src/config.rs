//! TOML configuration. Secrets can be given as `env:NAME` references.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub routing: RoutingConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
    pub models: BTreeMap<String, ModelConfig>,
    pub cache: crate::cache::CacheConfig,
    pub guardrails: crate::guardrails::GuardrailConfig,
    pub observability: crate::observability::ObservabilityConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub listen: String,
    /// Admin bearer token; `env:NAME` reads it from the environment.
    pub admin_token: String,
    pub database_url: String,
    pub max_body_bytes: usize,
    pub dashboard_dir: String,
    pub pricing_file: String,
    /// Used when `REDIS_URL` is not in the environment.
    pub redis_url: Option<String>,
    /// Requests from keys without a max_tokens cap get this default estimate for budgeting.
    pub default_max_output_tokens: u64,
    /// Request log writes are batched through a channel of this size.
    pub log_queue: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:8080".into(),
            admin_token: "env:GATEWAY_ADMIN_TOKEN".into(),
            database_url: "sqlite://gateway.db?mode=rwc".into(),
            max_body_bytes: 1024 * 1024,
            dashboard_dir: "dashboard".into(),
            pricing_file: "config/pricing.toml".into(),
            redis_url: None,
            default_max_output_tokens: 1024,
            log_queue: 4096,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    /// Attempts per target before failing over (1 = no same-target retry).
    pub max_attempts_per_target: u32,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
    /// Retry-After values longer than this skip straight to the next target.
    pub max_retry_after_ms: u64,
    pub request_timeout_ms: u64,
    pub first_token_timeout_ms: u64,
    pub breaker: BreakerConfig,
    pub ewma_alpha: f64,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            max_attempts_per_target: 2,
            base_backoff_ms: 100,
            max_backoff_ms: 2000,
            max_retry_after_ms: 5000,
            request_timeout_ms: 60_000,
            first_token_timeout_ms: 20_000,
            breaker: BreakerConfig::default(),
            ewma_alpha: 0.3,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BreakerConfig {
    pub failure_threshold: u32,
    pub open_ms: u64,
    pub half_open_probes: u32,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            open_ms: 30_000,
            half_open_probes: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    Openai,
    Anthropic,
    Gemini,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfig {
    #[serde(default)]
    pub kind: ProviderKind,
    pub base_url: String,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    #[default]
    Priority,
    Weighted,
    LowestLatency,
    LowestCost,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    #[serde(default)]
    pub strategy: Strategy,
    pub targets: Vec<TargetConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TargetConfig {
    pub provider: String,
    pub model: String,
    #[serde(default = "one")]
    pub weight: f64,
    #[serde(default = "one_u")]
    pub priority: u32,
    pub timeout_ms: Option<u64>,
    pub first_token_timeout_ms: Option<u64>,
}

fn one() -> f64 {
    1.0
}
fn one_u() -> u32 {
    1
}

/// Resolve `env:NAME` references; plain strings pass through.
pub fn resolve_secret(v: &str) -> Option<String> {
    match v.strip_prefix("env:") {
        Some(name) => std::env::var(name).ok().filter(|s| !s.is_empty()),
        None => Some(v.to_string()),
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading config {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        for (alias, m) in &self.models {
            anyhow::ensure!(!m.targets.is_empty(), "model `{alias}` has no targets");
            for t in &m.targets {
                anyhow::ensure!(
                    self.providers.contains_key(&t.provider),
                    "model `{alias}` references unknown provider `{}`",
                    t.provider
                );
                anyhow::ensure!(t.weight > 0.0, "model `{alias}` target weight must be > 0");
            }
        }
        Ok(())
    }

    pub fn admin_token(&self) -> Option<String> {
        resolve_secret(&self.server.admin_token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example() {
        let c = Config::parse(
            r#"
[providers.mock]
kind = "openai"
base_url = "http://localhost:1/v1"
[models.fast]
strategy = "weighted"
[[models.fast.targets]]
provider = "mock"
model = "m"
weight = 2
"#,
        )
        .unwrap();
        assert_eq!(c.models["fast"].strategy, Strategy::Weighted);
        assert_eq!(c.models["fast"].targets[0].weight, 2.0);
        assert_eq!(c.routing.max_attempts_per_target, 2);
    }

    #[test]
    fn rejects_unknown_provider() {
        let r = Config::parse("[models.x]\n[[models.x.targets]]\nprovider=\"nope\"\nmodel=\"m\"\n");
        assert!(r.is_err());
    }

    #[test]
    fn env_secret() {
        assert_eq!(resolve_secret("plain").as_deref(), Some("plain"));
        assert_eq!(resolve_secret("env:__DEFINITELY_UNSET_VAR__"), None);
    }
}
