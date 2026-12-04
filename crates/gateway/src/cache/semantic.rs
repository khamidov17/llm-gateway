//! Semantic cache: cosine similarity over a per-bucket vector index.
//!
//! A bucket is (virtual key, model, system prompt). The index behind it is
//! either in-process HNSW (`ann`, the default) or Redis Stack / RediSearch
//! (`semantic_redis`, `semantic_backend = "redis"` plus a Redis URL) so several
//! gateway instances share one cache.

use super::ann::{AnnConfig, AnnIndex};
use super::semantic_redis::RedisSemantic;
use super::{SemanticBackend, SemanticConfig};
use crate::pipeline::{CachedResponse, RequestContext};
use crate::types::ChatRequest;
use async_trait::async_trait;
use dashmap::DashMap;
use moka::sync::Cache as Moka;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

/// Vector storage behind the semantic cache. Embeddings are L2-normalised.
#[async_trait]
pub(super) trait SemanticIndex: Send + Sync {
    /// Best entry in `bucket` with cosine similarity >= `threshold`.
    async fn search(&self, bucket: &str, emb: &[f32], threshold: f32) -> Option<CachedResponse>;
    async fn insert(&self, bucket: &str, emb: Vec<f32>, resp: CachedResponse);
}

/// In-process HNSW, one index per bucket.
struct MemoryIndex {
    buckets: DashMap<String, Arc<AnnIndex<CachedResponse>>>,
    cfg: AnnConfig,
}

#[async_trait]
impl SemanticIndex for MemoryIndex {
    async fn search(&self, bucket: &str, emb: &[f32], threshold: f32) -> Option<CachedResponse> {
        let ix = self.buckets.get(bucket)?.clone();
        ix.search(emb, threshold).map(|(_, v)| v)
    }

    async fn insert(&self, bucket: &str, emb: Vec<f32>, resp: CachedResponse) {
        let ix = self
            .buckets
            .entry(bucket.to_string())
            .or_insert_with(|| Arc::new(AnnIndex::new(self.cfg)))
            .clone();
        ix.insert(&emb, resp);
    }
}

pub struct SemanticCache {
    index: Arc<dyn SemanticIndex>,
    /// Embeddings computed at lookup time, kept until the response is stored.
    pending: Moka<String, Arc<Vec<f32>>>,
    threshold: f32,
}

fn normalize(mut v: Vec<f32>) -> Option<Vec<f32>> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n == 0.0 || !n.is_finite() {
        return None;
    }
    v.iter_mut().for_each(|x| *x /= n);
    Some(v)
}

fn bucket_key(ctx: &RequestContext, req: &ChatRequest) -> String {
    let mut h = Sha256::new();
    h.update(ctx.key.id.as_bytes());
    h.update([0]);
    h.update(req.model.as_bytes());
    h.update([0]);
    h.update(req.system_text().as_bytes());
    hex::encode(h.finalize())
}

impl SemanticCache {
    pub fn new(
        cfg: &SemanticConfig,
        backend: SemanticBackend,
        ttl: Duration,
        redis_url: Option<&str>,
    ) -> Self {
        let max = cfg.max_entries_per_bucket.max(1);
        let index: Arc<dyn SemanticIndex> = match (backend, redis_url) {
            (SemanticBackend::Redis, Some(url)) => match RedisSemantic::new(url, ttl, max) {
                Ok(r) => {
                    tracing::info!("semantic cache backed by redis (RediSearch vector index)");
                    Arc::new(r)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "invalid redis url; semantic cache is in-memory");
                    Self::memory(max, ttl)
                }
            },
            (SemanticBackend::Redis, None) => {
                tracing::warn!(
                    "semantic_backend = \"redis\" needs a Redis URL (REDIS_URL or server.redis_url); using in-memory"
                );
                Self::memory(max, ttl)
            }
            (SemanticBackend::Memory, _) => Self::memory(max, ttl),
        };
        Self {
            index,
            pending: Moka::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(120))
                .build(),
            threshold: cfg.threshold,
        }
    }

    fn memory(max: usize, ttl: Duration) -> Arc<dyn SemanticIndex> {
        Arc::new(MemoryIndex {
            buckets: DashMap::new(),
            cfg: AnnConfig {
                max_entries: max,
                ttl,
            },
        })
    }

    pub async fn lookup(
        &self,
        ctx: &RequestContext,
        req: &ChatRequest,
        embed_model: &str,
        exact_key: &str,
    ) -> Option<CachedResponse> {
        let text = req.last_user_text().filter(|t| !t.trim().is_empty())?;
        let emb = match ctx.embedder.embed(embed_model, &text).await {
            Ok(v) => normalize(v)?,
            Err(e) => {
                tracing::debug!(error = %e, "semantic cache embedding failed");
                return None;
            }
        };
        let hit = self
            .index
            .search(&bucket_key(ctx, req), &emb, self.threshold)
            .await;
        if hit.is_none() {
            self.pending.insert(exact_key.to_string(), Arc::new(emb));
        }
        hit
    }

    pub async fn store(
        &self,
        ctx: &RequestContext,
        req: &ChatRequest,
        exact_key: &str,
        resp: CachedResponse,
    ) {
        let Some(emb) = self.pending.remove(exact_key) else {
            return;
        };
        self.index
            .insert(&bucket_key(ctx, req), (*emb).clone(), resp)
            .await;
    }
}
