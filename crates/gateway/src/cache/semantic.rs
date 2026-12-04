//! Semantic cache: cosine similarity over an in-memory index.

use super::SemanticConfig;
use crate::pipeline::{CachedResponse, RequestContext};
use crate::types::ChatRequest;
use dashmap::DashMap;
use moka::sync::Cache as Moka;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Entry {
    emb: Vec<f32>,
    resp: CachedResponse,
    at: Instant,
}

pub struct SemanticCache {
    buckets: DashMap<String, Vec<Entry>>,
    /// Embeddings computed at lookup time, kept until the response is stored.
    pending: Moka<String, Arc<Vec<f32>>>,
    threshold: f32,
    max_per_bucket: usize,
    ttl: Duration,
}

fn normalize(mut v: Vec<f32>) -> Option<Vec<f32>> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n == 0.0 || !n.is_finite() {
        return None;
    }
    v.iter_mut().for_each(|x| *x /= n);
    Some(v)
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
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
    pub fn new(cfg: &SemanticConfig, ttl: Duration) -> Self {
        Self {
            buckets: DashMap::new(),
            pending: Moka::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(120))
                .build(),
            threshold: cfg.threshold,
            max_per_bucket: cfg.max_entries_per_bucket.max(1),
            ttl,
        }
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
        let bucket = bucket_key(ctx, req);
        let hit = self.buckets.get(&bucket).and_then(|b| {
            b.iter()
                .filter(|e| e.at.elapsed() < self.ttl && e.emb.len() == emb.len())
                .map(|e| (dot(&e.emb, &emb), e))
                .filter(|(s, _)| *s >= self.threshold)
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, e)| e.resp.clone())
        });
        if hit.is_none() {
            self.pending.insert(exact_key.to_string(), Arc::new(emb));
        }
        hit
    }

    pub fn store(
        &self,
        ctx: &RequestContext,
        req: &ChatRequest,
        exact_key: &str,
        resp: CachedResponse,
    ) {
        let Some(emb) = self.pending.remove(exact_key) else {
            return;
        };
        let mut b = self.buckets.entry(bucket_key(ctx, req)).or_default();
        b.retain(|e| e.at.elapsed() < self.ttl);
        if b.len() >= self.max_per_bucket {
            b.remove(0);
        }
        b.push(Entry {
            emb: (*emb).clone(),
            resp,
            at: Instant::now(),
        });
    }
}
