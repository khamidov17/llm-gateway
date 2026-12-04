//! Model aliases, targets and target-ordering strategies.

use crate::breaker::Breaker;
use crate::config::{Config, Strategy};
use crate::cost::{cost, Pricing};
use crate::providers::{self, Provider};
use crate::tokens::{count_chat_input, Method, TokenCount};
use crate::types::{ChatRequest, Usage};
use parking_lot::Mutex;
use rand::Rng;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

pub struct Target {
    /// `provider/model`
    pub id: String,
    pub provider_name: String,
    pub provider: Arc<dyn Provider>,
    pub upstream_model: String,
    pub weight: f64,
    pub priority: u32,
    pub timeout: Duration,
    pub first_token_timeout: Duration,
    pub breaker: Breaker,
    pub price: Option<crate::cost::Price>,
    ewma_ttft_ms: Mutex<Option<f64>>,
}

impl Target {
    pub fn ewma_ttft_ms(&self) -> Option<f64> {
        *self.ewma_ttft_ms.lock()
    }

    pub fn record_latency(&self, ttft: Duration, alpha: f64) {
        let ms = ttft.as_secs_f64() * 1000.0;
        let mut g = self.ewma_ttft_ms.lock();
        *g = Some(match *g {
            Some(prev) => alpha * ms + (1.0 - alpha) * prev,
            None => ms,
        });
    }

    /// Blended price used for lowest-cost ordering (1 input + 1 output token).
    pub fn blended_cost(&self) -> f64 {
        self.price
            .map(|p| p.input_per_mtok + p.output_per_mtok)
            .unwrap_or(f64::MAX)
    }
}

pub struct Route {
    pub alias: String,
    pub strategy: Strategy,
    pub targets: Vec<Arc<Target>>,
}

/// What the ordering function needs to know about a target.
#[derive(Debug, Clone, Copy)]
pub struct View {
    pub priority: u32,
    pub weight: f64,
    pub latency_ms: Option<f64>,
    pub cost: f64,
}

/// Returns target indices in the order they should be tried.
pub fn order(strategy: Strategy, views: &[View], rng: &mut impl Rng) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..views.len()).collect();
    match strategy {
        Strategy::Priority => idx.sort_by_key(|&i| views[i].priority),
        Strategy::Weighted => {
            // Efraimidis-Spirakis: a weighted random permutation.
            let mut keyed: Vec<(f64, usize)> = idx
                .iter()
                .map(|&i| {
                    let u: f64 = rng.gen_range(f64::EPSILON..1.0);
                    (u.powf(1.0 / views[i].weight.max(f64::EPSILON)), i)
                })
                .collect();
            keyed.sort_by(|a, b| b.0.total_cmp(&a.0));
            idx = keyed.into_iter().map(|(_, i)| i).collect();
        }
        Strategy::LowestLatency => {
            // Unmeasured targets first so every target gets sampled.
            idx.sort_by(|&a, &b| {
                let la = views[a].latency_ms.unwrap_or(-1.0);
                let lb = views[b].latency_ms.unwrap_or(-1.0);
                la.total_cmp(&lb)
                    .then(views[a].priority.cmp(&views[b].priority))
            });
        }
        Strategy::LowestCost => {
            idx.sort_by(|&a, &b| {
                views[a]
                    .cost
                    .total_cmp(&views[b].cost)
                    .then(views[a].priority.cmp(&views[b].priority))
            });
        }
    }
    idx
}

impl Route {
    pub fn ordered(&self, rng: &mut impl Rng) -> Vec<Arc<Target>> {
        let views: Vec<View> = self
            .targets
            .iter()
            .map(|t| View {
                priority: t.priority,
                weight: t.weight,
                latency_ms: t.ewma_ttft_ms(),
                cost: t.blended_cost(),
            })
            .collect();
        order(self.strategy, &views, rng)
            .into_iter()
            .map(|i| self.targets[i].clone())
            .collect()
    }

    /// Conservative (highest) cost estimate over all targets.
    pub fn estimate_cost(&self, usage: Usage) -> f64 {
        self.targets
            .iter()
            .filter_map(|t| t.price)
            .map(|p| cost(p, usage))
            .fold(0.0, f64::max)
    }

    /// Worst-case reservation for a request: each target's own tokenizer counts
    /// the input (exactly for OpenAI-family models, heuristically otherwise) and
    /// `output_upper_bound` output tokens are assumed. Returns the highest USD
    /// figure over all targets, the highest input token count, and the least
    /// reliable counting method that contributed.
    pub fn estimate_reservation(&self, req: &ChatRequest, output_upper_bound: u64) -> Estimate {
        let mut seen: HashMap<&str, TokenCount> = HashMap::new();
        let mut est = Estimate {
            usd: 0.0,
            input_tokens: 0,
            method: Method::Exact,
        };
        for t in &self.targets {
            let c = *seen
                .entry(t.upstream_model.as_str())
                .or_insert_with(|| count_chat_input(&t.upstream_model, req));
            est.input_tokens = est.input_tokens.max(c.tokens);
            est.method = est.method.max(c.method);
            if let Some(p) = t.price {
                est.usd = est
                    .usd
                    .max(cost(p, Usage::new(c.tokens, output_upper_bound)));
            }
        }
        est
    }
}

/// Result of `Route::estimate_reservation`.
#[derive(Debug, Clone, Copy)]
pub struct Estimate {
    pub usd: f64,
    pub input_tokens: u64,
    pub method: Method,
}

pub struct Router {
    routes: HashMap<String, Arc<Route>>,
    providers: HashMap<String, Arc<dyn Provider>>,
    cfg: crate::config::RoutingConfig,
    pricing: Arc<Pricing>,
}

impl Router {
    pub fn build(
        cfg: &Config,
        pricing: Arc<Pricing>,
        http: reqwest::Client,
    ) -> anyhow::Result<Self> {
        let mut providers: HashMap<String, Arc<dyn Provider>> = HashMap::new();
        for (name, pc) in &cfg.providers {
            providers.insert(name.clone(), providers::build(name, pc, http.clone())?);
        }
        let mut r = Self {
            routes: HashMap::new(),
            providers,
            cfg: cfg.routing.clone(),
            pricing,
        };
        for (alias, m) in &cfg.models {
            let targets = m
                .targets
                .iter()
                .map(|t| {
                    r.make_target(
                        &t.provider,
                        &t.model,
                        t.weight,
                        t.priority,
                        t.timeout_ms,
                        t.first_token_timeout_ms,
                    )
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| anyhow::anyhow!("model `{alias}` references an unknown provider"))?;
            r.routes.insert(
                alias.clone(),
                Arc::new(Route {
                    alias: alias.clone(),
                    strategy: m.strategy,
                    targets,
                }),
            );
        }
        Ok(r)
    }

    fn make_target(
        &self,
        provider: &str,
        model: &str,
        weight: f64,
        priority: u32,
        timeout_ms: Option<u64>,
        ftt_ms: Option<u64>,
    ) -> Option<Arc<Target>> {
        let p = self.providers.get(provider)?.clone();
        Some(Arc::new(Target {
            id: format!("{provider}/{model}"),
            provider_name: provider.to_string(),
            provider: p,
            upstream_model: model.to_string(),
            weight,
            priority,
            timeout: Duration::from_millis(timeout_ms.unwrap_or(self.cfg.request_timeout_ms)),
            first_token_timeout: Duration::from_millis(
                ftt_ms.unwrap_or(self.cfg.first_token_timeout_ms),
            ),
            breaker: Breaker::new(self.cfg.breaker.clone()),
            price: self.pricing.price(provider, model),
            ewma_ttft_ms: Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &crate::config::RoutingConfig {
        &self.cfg
    }

    /// Resolve an alias, or `provider/model` for a direct single-target route.
    pub fn resolve(&self, model: &str) -> Option<Arc<Route>> {
        if let Some(r) = self.routes.get(model) {
            return Some(r.clone());
        }
        let (p, m) = model.split_once('/')?;
        let t = self.make_target(p, m, 1.0, 1, None, None)?;
        // Direct routes are rebuilt per call so they do not leak breaker state
        // for arbitrary model names; aliases are the supported long-lived path.
        Some(Arc::new(Route {
            alias: model.to_string(),
            strategy: Strategy::Priority,
            targets: vec![t],
        }))
    }

    pub fn aliases(&self) -> Vec<String> {
        let mut v: Vec<String> = self.routes.keys().cloned().collect();
        v.sort();
        v
    }

    pub fn routes(&self) -> impl Iterator<Item = &Arc<Route>> {
        self.routes.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    fn v(priority: u32, weight: f64, latency: Option<f64>, cost: f64) -> View {
        View {
            priority,
            weight,
            latency_ms: latency,
            cost,
        }
    }

    #[test]
    fn priority_order_is_stable() {
        let views = [
            v(2, 1.0, None, 0.0),
            v(1, 1.0, None, 0.0),
            v(1, 1.0, None, 0.0),
        ];
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(order(Strategy::Priority, &views, &mut rng), vec![1, 2, 0]);
    }

    #[test]
    fn weighted_respects_weights() {
        let views = [v(1, 9.0, None, 0.0), v(1, 1.0, None, 0.0)];
        let mut rng = StdRng::seed_from_u64(42);
        let first_heavy = (0..2000)
            .filter(|_| order(Strategy::Weighted, &views, &mut rng)[0] == 0)
            .count();
        assert!((1650..1950).contains(&first_heavy), "got {first_heavy}");
    }

    #[test]
    fn lowest_latency_samples_unknown_first() {
        let views = [
            v(1, 1.0, Some(300.0), 0.0),
            v(1, 1.0, Some(100.0), 0.0),
            v(1, 1.0, None, 0.0),
        ];
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(
            order(Strategy::LowestLatency, &views, &mut rng),
            vec![2, 1, 0]
        );
    }

    #[test]
    fn lowest_cost_orders_ascending() {
        let views = [
            v(1, 1.0, None, 5.0),
            v(2, 1.0, None, 1.0),
            v(1, 1.0, None, f64::MAX),
        ];
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(order(Strategy::LowestCost, &views, &mut rng), vec![1, 0, 2]);
    }
}
