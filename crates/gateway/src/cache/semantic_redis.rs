//! Semantic cache index in Redis Stack (RediSearch vector search), shared by
//! every gateway instance that points at the same Redis.
//!
//! Layout (one index per embedding dimension, because `DIM` is fixed per index):
//!
//! * documents: HASH `llmgw:sem:<dim>:<bucket>:<uuid>` with fields `bucket`
//!   (TAG), `emb` (FLOAT32 vector, HNSW, COSINE), `resp` (JSON), `exp` (expiry,
//!   unix ms). The index `llmgw:sem:idx:<dim>` covers prefix `llmgw:sem:<dim>:`.
//! * per-bucket recency list: ZSET `llmgw:semz:<dim>:<bucket>` (member = doc
//!   key, score = insert time in ms), used to cap entries per bucket.
//! * TTL: `EXPIRE` on every document (RediSearch drops expired documents).
//!
//! Lookup is a pre-filtered KNN query:
//! `(@bucket:{<bucket>})=>[KNN 2 @emb $vec AS dist]`; similarity is `1 - dist`.
//! Errors (Redis down, module missing) are logged and treated as cache misses.
//! Keys are not hash-tagged, so this targets a single Redis node (or Sentinel).

use super::exact::Wire;
use super::semantic::SemanticIndex;
use crate::pipeline::CachedResponse;
use async_trait::async_trait;
use dashmap::DashSet;
use redis::aio::ConnectionManager;
use redis::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::OnceCell;

const STORE_LUA: &str = r#"
-- KEYS[1] doc key, KEYS[2] bucket zset
-- ARGV: bucket, emb, resp, ttl_secs, now_ms, max_entries, exp_ms
redis.call('HSET', KEYS[1], 'bucket', ARGV[1], 'emb', ARGV[2], 'resp', ARGV[3], 'exp', ARGV[7])
redis.call('EXPIRE', KEYS[1], ARGV[4])
redis.call('ZADD', KEYS[2], ARGV[5], KEYS[1])
redis.call('EXPIRE', KEYS[2], ARGV[4])
-- drop bookkeeping for entries older than the TTL, then enforce the cap
redis.call('ZREMRANGEBYSCORE', KEYS[2], '-inf', tonumber(ARGV[5]) - tonumber(ARGV[4]) * 1000)
local over = redis.call('ZCARD', KEYS[2]) - tonumber(ARGV[6])
if over > 0 then
  local old = redis.call('ZPOPMIN', KEYS[2], over)
  for i = 1, #old, 2 do redis.call('DEL', old[i]) end
end
return 1
"#;

/// Upper bound for connecting and for each Redis round trip on the request path.
const OP_TIMEOUT: Duration = Duration::from_millis(500);
/// After a failure, skip Redis for this long so a dead Redis costs one timeout, not one per request.
const COOLDOWN_MS: u64 = 5_000;

pub struct RedisSemantic {
    client: redis::Client,
    conn: OnceCell<ConnectionManager>,
    ttl_secs: u64,
    max_per_bucket: usize,
    /// Dimensions whose index is known to exist.
    ensured: DashSet<usize>,
    store: redis::Script,
    warned: AtomicBool,
    /// Unix ms until which Redis is considered down.
    down_until: AtomicU64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn f32_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::BulkString(b) => Some(String::from_utf8_lossy(b).into_owned()),
        Value::SimpleString(s) => Some(s.clone()),
        Value::Int(i) => Some(i.to_string()),
        Value::Double(d) => Some(d.to_string()),
        _ => None,
    }
}

/// Parse a `FT.SEARCH ... RETURN 3 dist resp exp` reply into
/// `(similarity, response json, expiry ms)` rows. RESP2 shape:
/// `[total, key1, [f, v, f, v], key2, [...], ...]`.
pub(super) fn parse_search(reply: &Value) -> Vec<(f32, String, u64)> {
    let Value::Array(items) = reply else {
        return vec![];
    };
    let mut out = Vec::new();
    for pair in items.iter().skip(1).collect::<Vec<_>>().chunks(2) {
        let [_key, Value::Array(fields)] = pair else {
            continue;
        };
        let (mut dist, mut resp, mut exp) = (None, None, 0u64);
        for kv in fields.chunks(2) {
            let [k, v] = kv else { continue };
            match (text(k).as_deref(), text(v)) {
                (Some("dist"), Some(s)) => dist = s.parse::<f32>().ok(),
                (Some("resp"), Some(s)) => resp = Some(s),
                (Some("exp"), Some(s)) => exp = s.parse().unwrap_or(0),
                _ => {}
            }
        }
        if let (Some(d), Some(r)) = (dist, resp) {
            out.push((1.0 - d, r, exp));
        }
    }
    out
}

impl RedisSemantic {
    pub fn new(url: &str, ttl: Duration, max_per_bucket: usize) -> redis::RedisResult<Self> {
        Ok(Self {
            client: redis::Client::open(url)?,
            conn: OnceCell::new(),
            ttl_secs: ttl.as_secs().max(1),
            max_per_bucket,
            ensured: DashSet::new(),
            store: redis::Script::new(STORE_LUA),
            warned: AtomicBool::new(false),
            down_until: AtomicU64::new(0),
        })
    }

    fn is_down(&self) -> bool {
        now_ms() < self.down_until.load(Ordering::Relaxed)
    }

    fn mark_down(&self) {
        self.down_until
            .store(now_ms() + COOLDOWN_MS, Ordering::Relaxed);
    }

    async fn conn(&self) -> redis::RedisResult<ConnectionManager> {
        let connect = self
            .conn
            .get_or_try_init(|| ConnectionManager::new(self.client.clone()));
        match tokio::time::timeout(OP_TIMEOUT, connect).await {
            Ok(r) => r.cloned(),
            Err(_) => Err(redis::RedisError::from(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "redis connect timed out",
            ))),
        }
    }

    /// Run a command with the request-path timeout.
    async fn query<T: redis::FromRedisValue>(
        &self,
        cmd: &redis::Cmd,
        conn: &mut ConnectionManager,
    ) -> redis::RedisResult<T> {
        match tokio::time::timeout(OP_TIMEOUT, cmd.query_async(conn)).await {
            Ok(r) => r,
            Err(_) => Err(redis::RedisError::from(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "redis command timed out",
            ))),
        }
    }

    fn fail(&self, what: &str, e: &redis::RedisError) {
        self.mark_down();
        // First failure at warn level, the rest at debug, so a missing RediSearch
        // module does not flood the log on every request.
        if !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(error = %e, "redis semantic cache {what} failed (needs Redis Stack / RediSearch); treating as miss");
        } else {
            tracing::debug!(error = %e, "redis semantic cache {what} failed");
        }
    }

    async fn ensure_index(
        &self,
        conn: &mut ConnectionManager,
        dim: usize,
    ) -> redis::RedisResult<()> {
        if self.ensured.contains(&dim) {
            return Ok(());
        }
        let mut cmd = redis::cmd("FT.CREATE");
        cmd.arg(format!("llmgw:sem:idx:{dim}"))
            .arg("ON")
            .arg("HASH")
            .arg("PREFIX")
            .arg(1)
            .arg(format!("llmgw:sem:{dim}:"))
            .arg("SCHEMA")
            .arg("bucket")
            .arg("TAG")
            .arg("emb")
            .arg("VECTOR")
            .arg("HNSW")
            .arg(6)
            .arg("TYPE")
            .arg("FLOAT32")
            .arg("DIM")
            .arg(dim)
            .arg("DISTANCE_METRIC")
            .arg("COSINE");
        let r: redis::RedisResult<()> = self.query(&cmd, conn).await;
        match r {
            Ok(()) => {}
            Err(e) if e.to_string().to_lowercase().contains("already exists") => {}
            Err(e) => return Err(e),
        }
        self.ensured.insert(dim);
        Ok(())
    }
}

#[async_trait]
impl SemanticIndex for RedisSemantic {
    async fn search(&self, bucket: &str, emb: &[f32], threshold: f32) -> Option<CachedResponse> {
        let dim = emb.len();
        if self.is_down() {
            return None;
        }
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                self.fail("connect", &e);
                return None;
            }
        };
        if let Err(e) = self.ensure_index(&mut conn, dim).await {
            self.fail("index creation", &e);
            return None;
        }
        let mut cmd = redis::cmd("FT.SEARCH");
        cmd.arg(format!("llmgw:sem:idx:{dim}"))
            .arg(format!("(@bucket:{{{bucket}}})=>[KNN 2 @emb $vec AS dist]"))
            .arg("PARAMS")
            .arg(2)
            .arg("vec")
            .arg(f32_bytes(emb))
            .arg("SORTBY")
            .arg("dist")
            .arg("RETURN")
            .arg(3)
            .arg("dist")
            .arg("resp")
            .arg("exp")
            .arg("DIALECT")
            .arg(2);
        let reply: redis::RedisResult<Value> = self.query(&cmd, &mut conn).await;
        let reply = match reply {
            Ok(r) => r,
            Err(e) => {
                self.fail("search", &e);
                return None;
            }
        };
        let now = now_ms();
        parse_search(&reply)
            .into_iter()
            .filter(|(sim, _, exp)| *sim >= threshold && (*exp == 0 || *exp > now))
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .and_then(|(_, json, _)| serde_json::from_str::<Wire>(&json).ok())
            .map(CachedResponse::from)
    }

    async fn insert(&self, bucket: &str, emb: Vec<f32>, resp: CachedResponse) {
        let dim = emb.len();
        let Ok(json) = serde_json::to_string(&Wire::from(&resp)) else {
            return;
        };
        if self.is_down() {
            return;
        }
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                self.fail("connect", &e);
                return;
            }
        };
        if let Err(e) = self.ensure_index(&mut conn, dim).await {
            self.fail("index creation", &e);
            return;
        }
        let now = now_ms();
        let doc = format!("llmgw:sem:{dim}:{bucket}:{}", uuid::Uuid::new_v4().simple());
        let mut inv = self.store.key(doc);
        let invoke = inv
            .key(format!("llmgw:semz:{dim}:{bucket}"))
            .arg(bucket)
            .arg(f32_bytes(&emb))
            .arg(json)
            .arg(self.ttl_secs)
            .arg(now)
            .arg(self.max_per_bucket)
            .arg(now + self.ttl_secs * 1000)
            .invoke_async::<i64>(&mut conn);
        let r = match tokio::time::timeout(OP_TIMEOUT, invoke).await {
            Ok(r) => r,
            Err(_) => Err(redis::RedisError::from(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "redis command timed out",
            ))),
        };
        if let Err(e) = r {
            self.fail("store", &e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> Value {
        Value::BulkString(s.as_bytes().to_vec())
    }

    #[test]
    fn parses_ft_search_reply() {
        let reply = Value::Array(vec![
            Value::Int(2),
            b("k1"),
            Value::Array(vec![
                b("dist"),
                b("0.02"),
                b("resp"),
                b("{\"a\":1}"),
                b("exp"),
                b("1700000000000"),
            ]),
            b("k2"),
            Value::Array(vec![b("dist"), b("0.6"), b("resp"), b("{}")]),
        ]);
        let rows = parse_search(&reply);
        assert_eq!(rows.len(), 2);
        assert!((rows[0].0 - 0.98).abs() < 1e-6);
        assert_eq!(rows[0].1, "{\"a\":1}");
        assert_eq!(rows[0].2, 1_700_000_000_000);
        assert!((rows[1].0 - 0.4).abs() < 1e-6);
        assert_eq!(rows[1].2, 0);
        // empty result and garbage are tolerated
        assert!(parse_search(&Value::Array(vec![Value::Int(0)])).is_empty());
        assert!(parse_search(&Value::Nil).is_empty());
    }

    #[test]
    fn floats_are_little_endian_bytes() {
        assert_eq!(f32_bytes(&[1.0, -2.0]), [0, 0, 128, 63, 0, 0, 0, 192]);
    }
}
