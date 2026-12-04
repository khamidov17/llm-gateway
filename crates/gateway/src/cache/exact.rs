//! Exact-match cache: moka (L1) with optional Redis (L2).

use crate::pipeline::CachedResponse;
use crate::types::{ChatRequest, Usage};
use moka::future::Cache as Moka;
use redis::aio::ConnectionManager;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::OnceCell;

/// Stable key over everything that influences the completion. `stream` and
/// `user` are excluded so streamed and non-streamed requests share entries.
pub fn cache_key(key_id: &str, req: &ChatRequest) -> String {
    let mut extra = req.extra.clone();
    extra.remove("user");
    extra.remove("stream_options");
    // serde_json maps are ordered, so serialisation is canonical.
    let v = json!({
        "k": key_id,
        "model": req.model,
        "messages": req.messages,
        "temperature": req.temperature,
        "top_p": req.top_p,
        "max_tokens": req.output_cap(),
        "stop": req.stop,
        "tools": req.tools,
        "tool_choice": req.tool_choice,
        "extra": extra,
    });
    hex::encode(Sha256::digest(serde_json::to_vec(&v).unwrap_or_default()))
}

/// Serialised form of a cached response (also used by the Redis semantic backend).
#[derive(Serialize, Deserialize)]
pub(super) struct Wire {
    body: Value,
    provider: String,
    model: String,
    usage: Usage,
}

impl From<&CachedResponse> for Wire {
    fn from(e: &CachedResponse) -> Self {
        Self {
            body: e.body.clone(),
            provider: e.provider.clone(),
            model: e.model.clone(),
            usage: e.usage,
        }
    }
}

impl From<Wire> for CachedResponse {
    fn from(w: Wire) -> Self {
        Self {
            body: w.body,
            provider: w.provider,
            model: w.model,
            usage: w.usage,
        }
    }
}

pub struct ExactCache {
    l1: Moka<String, CachedResponse>,
    ttl: Duration,
    redis: Option<(redis::Client, OnceCell<ConnectionManager>)>,
    /// Unix ms until which Redis is skipped after a failed connect.
    down_until: AtomicU64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ExactCache {
    pub fn new(max_entries: u64, ttl: Duration, redis_url: Option<&str>) -> Self {
        let redis = redis_url.and_then(|u| match redis::Client::open(u) {
            Ok(c) => Some((c, OnceCell::new())),
            Err(e) => {
                tracing::warn!(error = %e, "invalid redis url, cache is memory-only");
                None
            }
        });
        Self {
            l1: Moka::builder()
                .max_capacity(max_entries)
                .time_to_live(ttl)
                .build(),
            ttl,
            redis,
            down_until: AtomicU64::new(0),
        }
    }

    async fn conn(&self) -> Option<ConnectionManager> {
        let (client, cell) = self.redis.as_ref()?;
        // ConnectionManager::new retries with backoff for a long time when Redis is
        // down; bound it and back off so a dead Redis cannot stall every request.
        if now_ms() < self.down_until.load(Ordering::Relaxed) {
            return None;
        }
        let connect = cell.get_or_try_init(|| ConnectionManager::new(client.clone()));
        match tokio::time::timeout(Duration::from_millis(500), connect).await {
            Ok(Ok(c)) => Some(c.clone()),
            other => {
                if let Ok(Err(e)) = &other {
                    tracing::warn!(error = %e, "redis cache unavailable");
                } else {
                    tracing::warn!("redis cache connect timed out");
                }
                self.down_until.store(now_ms() + 5_000, Ordering::Relaxed);
                None
            }
        }
    }

    pub async fn get(&self, key: &str) -> Option<CachedResponse> {
        if let Some(e) = self.l1.get(key).await {
            return Some(e);
        }
        let mut c = self.conn().await?;
        let raw: Option<String> = c.get(format!("llmgw:cache:{key}")).await.ok()?;
        let w: Wire = serde_json::from_str(&raw?).ok()?;
        let e = CachedResponse::from(w);
        self.l1.insert(key.to_string(), e.clone()).await;
        Some(e)
    }

    pub async fn put(&self, key: String, entry: CachedResponse) {
        if let Some(mut c) = self.conn().await {
            if let Ok(s) = serde_json::to_string(&Wire::from(&entry)) {
                let r: redis::RedisResult<()> = c
                    .set_ex(format!("llmgw:cache:{key}"), s, self.ttl.as_secs().max(1))
                    .await;
                if let Err(e) = r {
                    tracing::debug!(error = %e, "redis cache write failed");
                }
            }
        }
        self.l1.insert(key, entry).await;
    }
}
