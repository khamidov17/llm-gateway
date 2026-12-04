//! Exact and semantic response cache.
//!
//! * Exact: sha256 of the normalised request (scoped to the virtual key), served
//!   from moka in memory with an optional Redis second level.
//! * Semantic (opt-in per key): the last user message is embedded through the
//!   configured embeddings model and matched by cosine similarity against an
//!   in-memory index scoped by (key, model, system prompt).
//!
//! Only temperature-0 requests (or ones sent with `x-gateway-cache: force`) are
//! cached; `x-gateway-cache: bypass` skips the cache entirely.

pub mod ann;
mod exact;
mod semantic;
mod semantic_redis;

use crate::pipeline::{CacheKind, CacheLookup, CacheStore, CachedResponse, RequestContext};
use crate::types::ChatRequest;
use async_trait::async_trait;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    pub enabled: bool,
    pub ttl_secs: u64,
    pub max_entries: u64,
    /// Where the semantic index lives: `memory` (HNSW in this process) or `redis`
    /// (Redis Stack vector index shared by all instances; needs a Redis URL).
    pub semantic_backend: SemanticBackend,
    pub semantic: SemanticConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SemanticConfig {
    /// Gateway model alias used to compute embeddings. Semantic caching is a no-op without it.
    pub embedding_model: Option<String>,
    pub threshold: f32,
    /// Maximum entries per (key, model, system prompt) bucket.
    pub max_entries_per_bucket: usize,
}

/// `semantic_backend`: `memory` (HNSW in this process) or `redis` (RediSearch
/// vector index, needs Redis Stack and a Redis URL; shared across instances).
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SemanticBackend {
    #[default]
    Memory,
    Redis,
}

impl Default for SemanticConfig {
    fn default() -> Self {
        Self {
            embedding_model: None,
            threshold: 0.95,
            max_entries_per_bucket: 1000,
        }
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ttl_secs: 3600,
            max_entries: 10_000,
            semantic_backend: SemanticBackend::Memory,
            semantic: SemanticConfig::default(),
        }
    }
}

/// `redis_url` is set when multi-instance mode is on.
pub fn build(cfg: &CacheConfig, redis_url: Option<&str>) -> Arc<dyn CacheStore> {
    if !cfg.enabled {
        return Arc::new(crate::pipeline::NoopCache);
    }
    Arc::new(Cache::new(cfg, redis_url))
}

pub struct Cache {
    exact: exact::ExactCache,
    semantic: semantic::SemanticCache,
    sem_model: Option<String>,
}

impl Cache {
    pub fn new(cfg: &CacheConfig, redis_url: Option<&str>) -> Self {
        let ttl = Duration::from_secs(cfg.ttl_secs);
        Self {
            exact: exact::ExactCache::new(cfg.max_entries, ttl, redis_url),
            semantic: semantic::SemanticCache::new(
                &cfg.semantic,
                cfg.semantic_backend,
                ttl,
                redis_url,
            ),
            sem_model: cfg.semantic.embedding_model.clone(),
        }
    }
}

/// Whether this request may be cached: `Some(true)` cacheable, `Some(false)` explicit bypass.
fn cacheable(ctx: &RequestContext, req: &ChatRequest) -> bool {
    match ctx
        .headers
        .get("x-gateway-cache")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        Some(v) if v.eq_ignore_ascii_case("bypass") || v.eq_ignore_ascii_case("no-cache") => false,
        Some(v) if v.eq_ignore_ascii_case("force") => true,
        _ => req.temperature == Some(0.0),
    }
}

#[async_trait]
impl CacheStore for Cache {
    async fn lookup(&self, ctx: &RequestContext, req: &ChatRequest) -> CacheLookup {
        if !cacheable(ctx, req) {
            return CacheLookup::Miss { cacheable: false };
        }
        let key = exact::cache_key(&ctx.key.id, req);
        if let Some(entry) = self.exact.get(&key).await {
            return CacheLookup::Hit {
                entry,
                kind: CacheKind::Exact,
            };
        }
        if ctx.key.semantic_cache && req.tools.is_none() {
            if let Some(model) = &self.sem_model {
                if let Some(entry) = self.semantic.lookup(ctx, req, model, &key).await {
                    return CacheLookup::Hit {
                        entry,
                        kind: CacheKind::Semantic,
                    };
                }
            }
        }
        CacheLookup::Miss { cacheable: true }
    }

    async fn store(&self, ctx: &RequestContext, req: &ChatRequest, entry: CachedResponse) {
        let key = exact::cache_key(&ctx.key.id, req);
        if ctx.key.semantic_cache && req.tools.is_none() && self.sem_model.is_some() {
            self.semantic.store(ctx, req, &key, entry.clone()).await;
        }
        self.exact.put(key, entry).await;
    }
}

#[cfg(test)]
mod tests;
