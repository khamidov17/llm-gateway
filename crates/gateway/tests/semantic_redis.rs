//! Semantic cache on the Redis backend (RediSearch vector index), shared by two
//! "instances". Needs Redis Stack; skipped unless `TEST_REDIS_URL` is set:
//!
//! ```text
//! docker run -d --rm -p 6390:6379 redis/redis-stack-server:latest
//! TEST_REDIS_URL=redis://127.0.0.1:6390 cargo test -p llm-gateway --test semantic_redis
//! ```

use async_trait::async_trait;
use llm_gateway::cache::{Cache, CacheConfig, SemanticBackend};
use llm_gateway::error::GatewayError;
use llm_gateway::keys::{InjectionMode, VirtualKey};
use llm_gateway::pipeline::{
    CacheKind, CacheLookup, CacheStatus, CacheStore, CachedResponse, Embedder, RequestContext,
};
use llm_gateway::types::{ChatRequest, Usage};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn redis_url() -> Option<String> {
    let u = std::env::var("TEST_REDIS_URL")
        .ok()
        .filter(|s| !s.is_empty());
    if u.is_none() {
        eprintln!("TEST_REDIS_URL not set: skipping redis semantic cache test");
    }
    u
}

/// Lookup-table embedder: three unit-ish directions plus a paraphrase of the first.
struct Table;
#[async_trait]
impl Embedder for Table {
    async fn embed(&self, _m: &str, input: &str) -> Result<Vec<f32>, GatewayError> {
        Ok(match input {
            "capital of France?" => vec![1.0, 0.0, 0.0, 0.0],
            "what is France's capital city?" => vec![0.99, 0.05, 0.0, 0.0],
            "capital of Spain?" => vec![0.0, 1.0, 0.0, 0.0],
            "capital of Italy?" => vec![0.0, 0.0, 1.0, 0.0],
            _ => vec![0.0, 0.0, 0.0, 1.0],
        })
    }
}

fn ctx(key_id: &str) -> RequestContext {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-gateway-cache", "force".parse().unwrap());
    RequestContext {
        request_id: "r".into(),
        started: Instant::now(),
        key: Arc::new(VirtualKey {
            id: key_id.into(),
            name: "n".into(),
            team: None,
            allowed_models: vec![],
            rpm: None,
            tpm: None,
            monthly_budget_usd: None,
            max_tokens: None,
            semantic_cache: true,
            redact_upstream: false,
            injection_mode: InjectionMode::Off,
            created_at: 0,
        }),
        model: "m".into(),
        stream: false,
        headers,
        flags: vec![],
        cache_status: CacheStatus::Miss,
        embedder: Arc::new(Table),
    }
}

fn req(system: &str, user: &str) -> ChatRequest {
    serde_json::from_value(json!({
        "model": "m",
        "messages": [{"role":"system","content":system},{"role":"user","content":user}]
    }))
    .unwrap()
}

fn resp(text: &str) -> CachedResponse {
    CachedResponse {
        body: json!({"choices":[{"message":{"role":"assistant","content":text}}]}),
        provider: "mock".into(),
        model: "m".into(),
        usage: Usage::new(5, 5),
    }
}

fn instance(url: &str, ttl_secs: u64, max_per_bucket: usize) -> Cache {
    let mut cfg = CacheConfig {
        enabled: true,
        ttl_secs,
        semantic_backend: SemanticBackend::Redis,
        ..Default::default()
    };
    cfg.semantic.embedding_model = Some("embed".into());
    cfg.semantic.max_entries_per_bucket = max_per_bucket;
    Cache::new(&cfg, Some(url))
}

/// Unique per run so reruns and parallel tests do not see each other's entries.
fn unique(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn text_of(l: CacheLookup) -> Option<(CacheKind, String)> {
    match l {
        CacheLookup::Hit { entry, kind } => Some((
            kind,
            entry.body["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .to_string(),
        )),
        CacheLookup::Miss { .. } => None,
    }
}

#[tokio::test]
async fn two_instances_share_semantic_entries() {
    let Some(url) = redis_url() else { return };
    let (a, b) = (instance(&url, 3600, 100), instance(&url, 3600, 100));
    let x = ctx(&unique("share"));
    let france = req("sys", "capital of France?");
    assert!(text_of(a.lookup(&x, &france).await).is_none());
    a.store(&x, &france, resp("Paris")).await;

    // The other instance finds it semantically (paraphrase, cos about 0.999).
    let para = req("sys", "what is France's capital city?");
    assert_eq!(
        text_of(b.lookup(&x, &para).await),
        Some((CacheKind::Semantic, "Paris".to_string()))
    );
    // A different question does not hit (false-hit guard) ...
    assert!(text_of(b.lookup(&x, &req("sys", "capital of Spain?")).await).is_none());
    // ... nor does the same paraphrase under another system prompt or another key.
    assert!(text_of(
        b.lookup(&x, &req("other", "what is France's capital city?"))
            .await
    )
    .is_none());
    assert!(text_of(b.lookup(&ctx(&unique("other-key")), &para).await).is_none());
}

#[tokio::test]
async fn per_bucket_cap_evicts_the_oldest() {
    let Some(url) = redis_url() else { return };
    let c = instance(&url, 3600, 2);
    let x = ctx(&unique("cap"));
    for q in [
        "capital of France?",
        "capital of Spain?",
        "capital of Italy?",
    ] {
        let r = req("sys", q);
        assert!(text_of(c.lookup(&x, &r).await).is_none());
        c.store(&x, &r, resp(q)).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // France (oldest) was evicted; Spain and Italy remain.
    assert!(text_of(
        c.lookup(&x, &req("sys", "what is France's capital city?"))
            .await
    )
    .is_none());
    assert!(text_of(c.lookup(&x, &req("sys", "capital of Spain?")).await).is_some());
    assert!(text_of(c.lookup(&x, &req("sys", "capital of Italy?")).await).is_some());
}

#[tokio::test]
async fn entries_expire_after_the_ttl() {
    let Some(url) = redis_url() else { return };
    let c = instance(&url, 1, 100);
    let x = ctx(&unique("ttl"));
    let r = req("sys", "capital of France?");
    assert!(text_of(c.lookup(&x, &r).await).is_none());
    c.store(&x, &r, resp("Paris")).await;
    let para = req("sys", "what is France's capital city?");
    assert!(text_of(c.lookup(&x, &para).await).is_some());
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(text_of(c.lookup(&x, &para).await).is_none());
}

#[tokio::test]
async fn unreachable_redis_degrades_to_misses_quickly() {
    // Not gated on TEST_REDIS_URL: nothing listens on this port.
    let c = instance("redis://127.0.0.1:1", 3600, 10);
    let x = ctx(&unique("down"));
    let r = req("sys", "capital of France?");
    let para = req("sys", "what is France's capital city?");
    let t = Instant::now();
    assert!(text_of(c.lookup(&x, &r).await).is_none());
    c.store(&x, &r, resp("Paris")).await;
    // the semantic index is down, so a paraphrase misses instead of erroring
    assert!(text_of(c.lookup(&x, &para).await).is_none());
    // one connect timeout at most, then the cool-down makes later calls instant
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
}
