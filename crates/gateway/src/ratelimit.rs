//! Token-bucket rate limiting: in-memory, or Redis (atomic Lua script) when
//! `REDIS_URL` is set so several gateway instances share limits.

use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    pub allowed: bool,
    pub remaining: f64,
    /// How long until `cost` tokens will be available (zero when allowed).
    pub retry_after: Duration,
}

/// Pure token bucket; `capacity` tokens refilled over 60 seconds.
#[derive(Debug, Clone)]
pub struct Bucket {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    pub fn new(capacity: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            last: now,
        }
    }

    fn refill(&mut self, capacity: f64, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * capacity / 60.0).min(capacity);
        self.last = now;
    }

    pub fn try_take(&mut self, capacity: f64, cost: f64, now: Instant) -> Decision {
        self.refill(capacity, now);
        // A request larger than the whole bucket can never succeed; clamp so it
        // is admitted at full capacity instead of being stuck forever.
        let need = cost.min(capacity);
        if self.tokens >= need {
            self.tokens -= need;
            Decision {
                allowed: true,
                remaining: self.tokens,
                retry_after: Duration::ZERO,
            }
        } else {
            let missing = need - self.tokens;
            let secs = missing * 60.0 / capacity;
            Decision {
                allowed: false,
                remaining: self.tokens,
                retry_after: Duration::from_secs_f64(secs),
            }
        }
    }

    /// Positive delta refunds, negative deducts (floored at zero).
    pub fn adjust(&mut self, capacity: f64, delta: f64, now: Instant) {
        self.refill(capacity, now);
        self.tokens = (self.tokens + delta).clamp(0.0, capacity);
    }
}

#[async_trait]
pub trait RateLimiter: Send + Sync {
    /// `name` identifies the bucket, e.g. `<key id>:rpm`.
    async fn try_take(&self, name: &str, capacity: u64, cost: u64) -> Decision;
    async fn adjust(&self, name: &str, capacity: u64, delta: i64);
}

#[derive(Default)]
pub struct MemoryLimiter {
    buckets: DashMap<String, Mutex<Bucket>>,
}

impl MemoryLimiter {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl RateLimiter for MemoryLimiter {
    async fn try_take(&self, name: &str, capacity: u64, cost: u64) -> Decision {
        let now = Instant::now();
        let cap = capacity as f64;
        let entry = self
            .buckets
            .entry(name.to_string())
            .or_insert_with(|| Mutex::new(Bucket::new(cap, now)));
        let d = entry.lock().try_take(cap, cost as f64, now);
        d
    }

    async fn adjust(&self, name: &str, capacity: u64, delta: i64) {
        let now = Instant::now();
        let cap = capacity as f64;
        if let Some(b) = self.buckets.get(name) {
            b.lock().adjust(cap, delta as f64, now);
        }
    }
}

const LUA_TAKE: &str = r#"
local cap = tonumber(ARGV[1])
local cost = math.min(tonumber(ARGV[2]), cap)
local now = tonumber(ARGV[3])
local data = redis.call('HMGET', KEYS[1], 't', 'ts')
local tokens = tonumber(data[1])
local ts = tonumber(data[2])
if tokens == nil then tokens = cap; ts = now end
tokens = math.min(cap, tokens + math.max(0, now - ts) * cap / 60000)
local allowed = 0
local retry = 0
if tokens >= cost then
  tokens = tokens - cost
  allowed = 1
else
  retry = math.ceil((cost - tokens) * 60000 / cap)
end
redis.call('HSET', KEYS[1], 't', tostring(tokens), 'ts', tostring(now))
redis.call('PEXPIRE', KEYS[1], 120000)
return {allowed, tostring(tokens), retry}
"#;

const LUA_ADJUST: &str = r#"
local cap = tonumber(ARGV[1])
local delta = tonumber(ARGV[2])
local now = tonumber(ARGV[3])
local data = redis.call('HMGET', KEYS[1], 't', 'ts')
local tokens = tonumber(data[1])
local ts = tonumber(data[2])
if tokens == nil then return 0 end
tokens = math.min(cap, tokens + math.max(0, now - ts) * cap / 60000)
tokens = math.max(0, math.min(cap, tokens + delta))
redis.call('HSET', KEYS[1], 't', tostring(tokens), 'ts', tostring(now))
redis.call('PEXPIRE', KEYS[1], 120000)
return 1
"#;

pub struct RedisLimiter {
    conn: redis::aio::ConnectionManager,
    take: redis::Script,
    adjust: redis::Script,
    fallback: MemoryLimiter,
}

impl RedisLimiter {
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let client = redis::Client::open(url)?;
        let conn = redis::aio::ConnectionManager::new(client).await?;
        Ok(Self {
            conn,
            take: redis::Script::new(LUA_TAKE),
            adjust: redis::Script::new(LUA_ADJUST),
            fallback: MemoryLimiter::new(),
        })
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[async_trait]
impl RateLimiter for RedisLimiter {
    async fn try_take(&self, name: &str, capacity: u64, cost: u64) -> Decision {
        let mut conn = self.conn.clone();
        let r: redis::RedisResult<(i64, String, i64)> = self
            .take
            .key(format!("llmgw:rl:{name}"))
            .arg(capacity)
            .arg(cost)
            .arg(now_ms())
            .invoke_async(&mut conn)
            .await;
        match r {
            Ok((allowed, tokens, retry_ms)) => Decision {
                allowed: allowed == 1,
                remaining: tokens.parse().unwrap_or(0.0),
                retry_after: Duration::from_millis(retry_ms.max(0) as u64),
            },
            Err(e) => {
                // Fail open to the local limiter rather than rejecting traffic.
                tracing::warn!(error = %e, "redis rate limiter unavailable, using local bucket");
                self.fallback.try_take(name, capacity, cost).await
            }
        }
    }

    async fn adjust(&self, name: &str, capacity: u64, delta: i64) {
        let mut conn = self.conn.clone();
        let r: redis::RedisResult<i64> = self
            .adjust
            .key(format!("llmgw:rl:{name}"))
            .arg(capacity)
            .arg(delta)
            .arg(now_ms())
            .invoke_async(&mut conn)
            .await;
        if let Err(e) = r {
            tracing::warn!(error = %e, "redis rate limiter adjust failed");
            self.fallback.adjust(name, capacity, delta).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_drains_and_refills() {
        let t0 = Instant::now();
        let mut b = Bucket::new(60.0, t0);
        for _ in 0..60 {
            assert!(b.try_take(60.0, 1.0, t0).allowed);
        }
        let d = b.try_take(60.0, 1.0, t0);
        assert!(!d.allowed);
        assert_eq!(d.retry_after, Duration::from_secs(1));
        // 1 token/sec refill
        assert!(
            b.try_take(60.0, 1.0, t0 + Duration::from_millis(1100))
                .allowed
        );
    }

    #[test]
    fn oversized_cost_is_clamped_not_stuck() {
        let t0 = Instant::now();
        let mut b = Bucket::new(100.0, t0);
        assert!(b.try_take(100.0, 5000.0, t0).allowed);
        assert!(!b.try_take(100.0, 1.0, t0).allowed);
    }

    #[test]
    fn adjust_refunds_and_caps() {
        let t0 = Instant::now();
        let mut b = Bucket::new(10.0, t0);
        assert!(b.try_take(10.0, 10.0, t0).allowed);
        b.adjust(10.0, 4.0, t0);
        assert!(b.try_take(10.0, 4.0, t0).allowed);
        b.adjust(10.0, 100.0, t0);
        assert!(b.try_take(10.0, 10.0, t0).allowed);
        assert!(!b.try_take(10.0, 1.0, t0).allowed);
    }

    #[tokio::test]
    async fn memory_limiter_per_name() {
        let l = MemoryLimiter::new();
        assert!(l.try_take("a", 1, 1).await.allowed);
        assert!(!l.try_take("a", 1, 1).await.allowed);
        assert!(l.try_take("b", 1, 1).await.allowed);
    }
}
