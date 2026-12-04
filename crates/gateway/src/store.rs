//! SQLite persistence: virtual keys and the request/usage ledger.

use crate::keys::{InjectionMode, VirtualKey};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use std::str::FromStr;

const SCHEMA: &str = include_str!("../migrations/0001_init.sql");

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RequestRecord {
    pub id: String,
    pub ts: i64,
    pub key_id: String,
    pub key_name: String,
    pub model: String,
    pub provider: String,
    pub upstream_model: String,
    pub status: u16,
    pub stream: bool,
    pub latency_ms: u64,
    pub ttft_ms: Option<u64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub cache: String,
    pub error_type: Option<String>,
    pub flags: String,
    pub prompt_preview: String,
}

#[derive(Debug, Clone, Default)]
pub struct UsageQuery {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct UsageGroup {
    pub key: String,
    pub requests: u64,
    pub errors: u64,
    pub cache_hits: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
}

pub struct NewKey<'a> {
    pub key: &'a VirtualKey,
    pub key_hash: &'a str,
    pub key_prefix: &'a str,
}

impl Store {
    pub async fn open(url: &str) -> Result<Self, sqlx::Error> {
        let opts = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(5));
        let in_memory = url.contains(":memory:") || url.contains("mode=memory");
        let pool = SqlitePoolOptions::new()
            .max_connections(if in_memory { 1 } else { 8 })
            .connect_with(opts)
            .await?;
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        Ok(Self { pool })
    }

    pub async fn insert_key(&self, n: NewKey<'_>) -> Result<(), sqlx::Error> {
        let k = n.key;
        sqlx::query(
            "INSERT INTO api_keys (id, name, team, key_hash, key_prefix, allowed_models, rpm, tpm, \
             monthly_budget_usd, max_tokens, semantic_cache, redact_upstream, injection_mode, created_at) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&k.id)
        .bind(&k.name)
        .bind(&k.team)
        .bind(n.key_hash)
        .bind(n.key_prefix)
        .bind(serde_json::to_string(&k.allowed_models).unwrap_or_else(|_| "[]".into()))
        .bind(k.rpm.map(|v| v as i64))
        .bind(k.tpm.map(|v| v as i64))
        .bind(k.monthly_budget_usd)
        .bind(k.max_tokens.map(|v| v as i64))
        .bind(k.semantic_cache)
        .bind(k.redact_upstream)
        .bind(k.injection_mode.as_str())
        .bind(k.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn row_to_key(r: &sqlx::sqlite::SqliteRow) -> Result<(String, VirtualKey), sqlx::Error> {
        let allowed: String = r.try_get("allowed_models")?;
        let mode: String = r.try_get("injection_mode")?;
        let key = VirtualKey {
            id: r.try_get("id")?,
            name: r.try_get("name")?,
            team: r.try_get("team")?,
            allowed_models: serde_json::from_str(&allowed).unwrap_or_default(),
            rpm: r.try_get::<Option<i64>, _>("rpm")?.map(|v| v as u64),
            tpm: r.try_get::<Option<i64>, _>("tpm")?.map(|v| v as u64),
            monthly_budget_usd: r.try_get("monthly_budget_usd")?,
            max_tokens: r.try_get::<Option<i64>, _>("max_tokens")?.map(|v| v as u64),
            semantic_cache: r.try_get("semantic_cache")?,
            redact_upstream: r.try_get("redact_upstream")?,
            injection_mode: InjectionMode::parse(&mode),
            created_at: r.try_get("created_at")?,
        };
        Ok((r.try_get("key_hash")?, key))
    }

    /// All non-revoked keys with their secret hash.
    pub async fn active_keys(&self) -> Result<Vec<(String, VirtualKey)>, sqlx::Error> {
        let rows =
            sqlx::query("SELECT * FROM api_keys WHERE revoked_at IS NULL ORDER BY created_at")
                .fetch_all(&self.pool)
                .await?;
        rows.iter().map(Self::row_to_key).collect()
    }

    /// Returns true when a key was revoked.
    pub async fn revoke_key(&self, id: &str, now_ms: i64) -> Result<bool, sqlx::Error> {
        let r =
            sqlx::query("UPDATE api_keys SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
                .bind(now_ms)
                .bind(id)
                .execute(&self.pool)
                .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn insert_request(&self, r: &RequestRecord) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT OR REPLACE INTO requests (id, ts, key_id, key_name, model, provider, upstream_model, status, \
             stream, latency_ms, ttft_ms, input_tokens, output_tokens, cost_usd, cache, error_type, flags, prompt_preview) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&r.id)
        .bind(r.ts)
        .bind(&r.key_id)
        .bind(&r.key_name)
        .bind(&r.model)
        .bind(&r.provider)
        .bind(&r.upstream_model)
        .bind(r.status as i64)
        .bind(r.stream)
        .bind(r.latency_ms as i64)
        .bind(r.ttft_ms.map(|v| v as i64))
        .bind(r.input_tokens as i64)
        .bind(r.output_tokens as i64)
        .bind(r.cost_usd)
        .bind(&r.cache)
        .bind(&r.error_type)
        .bind(&r.flags)
        .bind(&r.prompt_preview)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn spent_since(&self, key_id: &str, since_ms: i64) -> Result<f64, sqlx::Error> {
        let r = sqlx::query(
            "SELECT COALESCE(SUM(cost_usd), 0.0) AS s FROM requests WHERE key_id = ? AND ts >= ?",
        )
        .bind(key_id)
        .bind(since_ms)
        .fetch_one(&self.pool)
        .await?;
        r.try_get("s")
    }

    pub async fn recent_requests(
        &self,
        limit: i64,
        key_id: Option<&str>,
    ) -> Result<Vec<RequestRecord>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT * FROM requests WHERE (?1 IS NULL OR key_id = ?1) ORDER BY ts DESC, rowid DESC LIMIT ?2",
        )
        .bind(key_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(RequestRecord {
                    id: r.try_get("id")?,
                    ts: r.try_get("ts")?,
                    key_id: r.try_get("key_id")?,
                    key_name: r.try_get("key_name")?,
                    model: r.try_get("model")?,
                    provider: r.try_get("provider")?,
                    upstream_model: r.try_get("upstream_model")?,
                    status: r.try_get::<i64, _>("status")? as u16,
                    stream: r.try_get("stream")?,
                    latency_ms: r.try_get::<i64, _>("latency_ms")? as u64,
                    ttft_ms: r.try_get::<Option<i64>, _>("ttft_ms")?.map(|v| v as u64),
                    input_tokens: r.try_get::<i64, _>("input_tokens")? as u64,
                    output_tokens: r.try_get::<i64, _>("output_tokens")? as u64,
                    cost_usd: r.try_get("cost_usd")?,
                    cache: r.try_get("cache")?,
                    error_type: r.try_get("error_type")?,
                    flags: r.try_get("flags")?,
                    prompt_preview: r.try_get("prompt_preview")?,
                })
            })
            .collect()
    }

    /// Aggregate usage grouped by `key` | `model` | `provider`, or by time bucket
    /// (`bucket_ms` > 0, group column ignored) for time series.
    pub async fn usage(
        &self,
        group_by: &str,
        q: &UsageQuery,
    ) -> Result<Vec<UsageGroup>, sqlx::Error> {
        let col = match group_by {
            "model" => "model",
            "provider" => "provider",
            _ => "key_name",
        };
        self.usage_by_expr(col, q).await
    }

    /// Time series with `bucket_ms` wide buckets; `key` is the bucket start (ms).
    pub async fn usage_series(
        &self,
        bucket_ms: i64,
        q: &UsageQuery,
    ) -> Result<Vec<UsageGroup>, sqlx::Error> {
        let bucket_ms = bucket_ms.max(1000);
        let expr = format!("CAST((ts / {bucket_ms}) * {bucket_ms} AS TEXT)");
        let mut v = self.usage_by_expr(&expr, q).await?;
        v.sort_by_key(|g| g.key.parse::<i64>().unwrap_or(0));
        Ok(v)
    }

    async fn usage_by_expr(
        &self,
        expr: &str,
        q: &UsageQuery,
    ) -> Result<Vec<UsageGroup>, sqlx::Error> {
        // `expr` is chosen from a fixed set above, never user input.
        let sql = format!(
            "SELECT {expr} AS g, ts, latency_ms, status, cache, input_tokens, output_tokens, cost_usd \
             FROM requests WHERE (?1 IS NULL OR ts >= ?1) AND (?2 IS NULL OR ts < ?2) ORDER BY g"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(q.from_ms)
            .bind(q.to_ms)
            .fetch_all(&self.pool)
            .await?;
        let mut out: Vec<UsageGroup> = Vec::new();
        let mut lat: Vec<Vec<f64>> = Vec::new();
        for r in &rows {
            let g: String = r.try_get("g")?;
            if out.last().map(|x| x.key != g).unwrap_or(true) {
                out.push(UsageGroup {
                    key: g,
                    ..Default::default()
                });
                lat.push(Vec::new());
            }
            let (Some(cur), Some(l)) = (out.last_mut(), lat.last_mut()) else {
                continue;
            };
            cur.requests += 1;
            if r.try_get::<i64, _>("status")? >= 400 {
                cur.errors += 1;
            }
            let cache: String = r.try_get("cache")?;
            if cache == "hit" || cache == "semantic" {
                cur.cache_hits += 1;
            }
            cur.input_tokens += r.try_get::<i64, _>("input_tokens")? as u64;
            cur.output_tokens += r.try_get::<i64, _>("output_tokens")? as u64;
            cur.cost_usd += r.try_get::<f64, _>("cost_usd")?;
            l.push(r.try_get::<i64, _>("latency_ms")? as f64);
        }
        for (g, mut l) in out.iter_mut().zip(lat) {
            l.sort_by(|a, b| a.total_cmp(b));
            g.latency_p50_ms = percentile(&l, 0.50);
            g.latency_p95_ms = percentile(&l, 0.95);
        }
        Ok(out)
    }
}

/// Nearest-rank percentile of a sorted slice.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(
        id: &str,
        key: &str,
        model: &str,
        ts: i64,
        status: u16,
        lat: u64,
        cost: f64,
    ) -> RequestRecord {
        RequestRecord {
            id: id.into(),
            ts,
            key_id: key.into(),
            key_name: key.into(),
            model: model.into(),
            provider: "p".into(),
            upstream_model: "u".into(),
            status,
            stream: false,
            latency_ms: lat,
            ttft_ms: None,
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: cost,
            cache: if id == "c" {
                "hit".into()
            } else {
                "miss".into()
            },
            error_type: None,
            flags: String::new(),
            prompt_preview: String::new(),
        }
    }

    #[test]
    fn percentile_nearest_rank() {
        let v: Vec<f64> = (1..=100).map(|x| x as f64).collect();
        assert_eq!(percentile(&v, 0.5), 50.0);
        assert_eq!(percentile(&v, 0.95), 95.0);
        assert_eq!(percentile(&[], 0.5), 0.0);
    }

    #[tokio::test]
    async fn usage_groups_and_spend() {
        let s = Store::open("sqlite::memory:").await.unwrap();
        s.insert_request(&rec("a", "k1", "m1", 1000, 200, 100, 0.5))
            .await
            .unwrap();
        s.insert_request(&rec("b", "k1", "m2", 2000, 500, 300, 0.25))
            .await
            .unwrap();
        s.insert_request(&rec("c", "k2", "m1", 3000, 200, 50, 0.0))
            .await
            .unwrap();
        let g = s.usage("key", &UsageQuery::default()).await.unwrap();
        assert_eq!(g.len(), 2);
        let k1 = g.iter().find(|x| x.key == "k1").unwrap();
        assert_eq!((k1.requests, k1.errors), (2, 1));
        assert!((k1.cost_usd - 0.75).abs() < 1e-9);
        let k2 = g.iter().find(|x| x.key == "k2").unwrap();
        assert_eq!(k2.cache_hits, 1);
        assert!((s.spent_since("k1", 1500).await.unwrap() - 0.25).abs() < 1e-9);
        let ranged = s
            .usage(
                "model",
                &UsageQuery {
                    from_ms: Some(1500),
                    to_ms: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(ranged.iter().map(|g| g.requests).sum::<u64>(), 2);
        let series = s.usage_series(2000, &UsageQuery::default()).await.unwrap();
        assert_eq!(series.len(), 2);
        let recent = s.recent_requests(2, None).await.unwrap();
        assert_eq!(recent[0].id, "c");
    }
}
