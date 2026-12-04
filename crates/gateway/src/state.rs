//! Shared application state.

use crate::auth::KeyCache;
use crate::budget::Budgets;
use crate::config::Config;
use crate::cost::Pricing;
use crate::error::GatewayError;
use crate::exec;
use crate::pipeline::{Embedder, Pipeline, Telemetry};
use crate::ratelimit::{MemoryLimiter, RateLimiter, RedisLimiter};
use crate::router::Router;
use crate::store::{RequestRecord, Store};
use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

pub struct AppState {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub keys: KeyCache,
    pub router: Arc<Router>,
    pub limiter: Arc<dyn RateLimiter>,
    pub budgets: Budgets,
    pub pricing: Arc<Pricing>,
    pub pipeline: Pipeline,
    pub log_tx: mpsc::Sender<RequestRecord>,
    pub admin_token: Option<String>,
    pub embedder: Arc<dyn Embedder>,
    pub started: Instant,
}

impl AppState {
    /// Build state from config using the platform modules (cache, guardrails, observability).
    pub async fn build(cfg: Config) -> anyhow::Result<Arc<Self>> {
        let redis_url = std::env::var("REDIS_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| cfg.server.redis_url.clone());
        let telemetry = crate::observability::init(&cfg.observability);
        let pipeline = Pipeline {
            cache: crate::cache::build(&cfg.cache, redis_url.as_deref()),
            guardrails: crate::guardrails::build(&cfg.guardrails),
            telemetry,
        };
        Self::build_with(cfg, pipeline, redis_url).await
    }

    pub async fn build_with(
        cfg: Config,
        pipeline: Pipeline,
        redis_url: Option<String>,
    ) -> anyhow::Result<Arc<Self>> {
        let store = Store::open(&cfg.server.database_url).await?;
        let keys = KeyCache::load(store.clone())
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let pricing = Arc::new(Pricing::load(Path::new(&cfg.server.pricing_file))?);
        let http = reqwest::Client::builder()
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .pool_max_idle_per_host(4096)
            .tcp_nodelay(true)
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()?;
        let router = Arc::new(Router::build(&cfg, pricing.clone(), http)?);
        let limiter: Arc<dyn RateLimiter> = match redis_url {
            Some(url) => match RedisLimiter::connect(&url).await {
                Ok(l) => {
                    tracing::info!("rate limiting backed by redis");
                    Arc::new(l)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "redis unavailable; using in-memory rate limits");
                    Arc::new(MemoryLimiter::new())
                }
            },
            None => Arc::new(MemoryLimiter::new()),
        };
        let (log_tx, mut log_rx) = mpsc::channel::<RequestRecord>(cfg.server.log_queue.max(16));
        let writer = store.clone();
        tokio::spawn(async move {
            while let Some(rec) = log_rx.recv().await {
                if let Err(e) = writer.insert_request(&rec).await {
                    tracing::error!(error = %e, "failed to write request log");
                }
            }
        });
        let embedder: Arc<dyn Embedder> = Arc::new(RouterEmbedder {
            router: router.clone(),
            telemetry: pipeline.telemetry.clone(),
            cfg: cfg.routing.clone(),
        });
        let admin_token = cfg.admin_token();
        if admin_token.is_none() {
            tracing::warn!("no admin token configured; /admin endpoints are disabled");
        }
        Ok(Arc::new(Self {
            budgets: Budgets::new(store.clone()),
            cfg: Arc::new(cfg),
            store,
            keys,
            router,
            limiter,
            pricing,
            pipeline,
            log_tx,
            admin_token,
            embedder,
            started: Instant::now(),
        }))
    }
}

/// Embeds through the configured routes (used by the semantic cache).
struct RouterEmbedder {
    router: Arc<Router>,
    telemetry: Arc<dyn Telemetry>,
    cfg: crate::config::RoutingConfig,
}

#[async_trait]
impl Embedder for RouterEmbedder {
    async fn embed(&self, model: &str, input: &str) -> Result<Vec<f32>, GatewayError> {
        let route = self
            .router
            .resolve(model)
            .ok_or_else(|| GatewayError::ModelNotFound(model.to_string()))?;
        let body = serde_json::json!({"model": model, "input": input});
        let done = exec::execute_embeddings(
            &self.cfg,
            self.telemetry.as_ref(),
            "embed-internal",
            &route,
            &body,
        )
        .await?;
        done.value
            .pointer("/data/0/embedding")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_f64().map(|f| f as f32))
                    .collect()
            })
            .ok_or_else(|| GatewayError::Internal("embedding response missing vector".into()))
    }
}
