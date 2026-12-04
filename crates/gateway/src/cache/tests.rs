use super::*;
use crate::error::GatewayError;
use crate::keys::{InjectionMode, VirtualKey};
use crate::pipeline::{CacheStatus, Embedder};
use crate::types::Usage;
use serde_json::json;
use std::time::Instant;

/// Embeds by lookup table; unknown text maps to an orthogonal-ish vector.
struct TableEmbedder;
#[async_trait]
impl Embedder for TableEmbedder {
    async fn embed(&self, _m: &str, input: &str) -> Result<Vec<f32>, GatewayError> {
        Ok(match input {
            "capital of France?" => vec![1.0, 0.0, 0.0],
            "what is France's capital city?" => vec![0.99, 0.05, 0.0],
            "capital of Spain?" => vec![0.6, 0.8, 0.0],
            _ => vec![0.0, 0.0, 1.0],
        })
    }
}

fn ctx(semantic: bool, key_id: &str, force: bool) -> RequestContext {
    let mut headers = axum::http::HeaderMap::new();
    if force {
        headers.insert("x-gateway-cache", "force".parse().unwrap());
    }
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
            semantic_cache: semantic,
            redact_upstream: false,
            injection_mode: InjectionMode::Off,
            created_at: 0,
        }),
        model: "m".into(),
        stream: false,
        headers,
        flags: vec![],
        cache_status: CacheStatus::Miss,
        embedder: Arc::new(TableEmbedder),
    }
}

fn req(system: &str, user: &str, temp: Option<f64>) -> ChatRequest {
    serde_json::from_value(json!({
        "model": "m",
        "temperature": temp,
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

fn cache() -> Cache {
    let mut cfg = CacheConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.semantic.embedding_model = Some("embed".into());
    Cache::new(&cfg, None)
}

#[tokio::test]
async fn exact_hit_miss_and_gating() {
    let c = cache();
    let x = ctx(false, "k1", false);
    let r = req("s", "hello", Some(0.0));
    assert!(matches!(
        c.lookup(&x, &r).await,
        CacheLookup::Miss { cacheable: true }
    ));
    c.store(&x, &r, resp("hi")).await;
    match c.lookup(&x, &r).await {
        CacheLookup::Hit { entry, kind } => {
            assert_eq!(kind, CacheKind::Exact);
            assert_eq!(entry.body["choices"][0]["message"]["content"], "hi");
        }
        _ => panic!("expected hit"),
    }
    // Different key does not share entries.
    assert!(matches!(
        c.lookup(&ctx(false, "k2", false), &r).await,
        CacheLookup::Miss { .. }
    ));
    // Non-zero temperature is not cacheable unless forced.
    let hot = req("s", "hello", Some(0.7));
    assert!(matches!(
        c.lookup(&x, &hot).await,
        CacheLookup::Miss { cacheable: false }
    ));
    assert!(matches!(
        c.lookup(&ctx(false, "k1", true), &hot).await,
        CacheLookup::Miss { cacheable: true }
    ));
    // stream flag does not change the key.
    let mut s = r.clone();
    s.stream = true;
    assert!(matches!(c.lookup(&x, &s).await, CacheLookup::Hit { .. }));
}

#[tokio::test]
async fn semantic_hit_threshold_and_false_hit_guard() {
    let c = cache();
    let x = ctx(true, "k1", false);
    let a = req("sys", "capital of France?", Some(0.0));
    assert!(matches!(
        c.lookup(&x, &a).await,
        CacheLookup::Miss { cacheable: true }
    ));
    c.store(&x, &a, resp("Paris")).await;

    // Paraphrase above the 0.95 threshold hits semantically.
    let b = req("sys", "what is France's capital city?", Some(0.0));
    assert!(matches!(
        c.lookup(&x, &b).await,
        CacheLookup::Hit {
            kind: CacheKind::Semantic,
            ..
        }
    ));
    // Different question (cosine 0.6) must not hit: the false-hit check.
    let d = req("sys", "capital of Spain?", Some(0.0));
    assert!(matches!(c.lookup(&x, &d).await, CacheLookup::Miss { .. }));
    // Same paraphrase under another system prompt lives in another bucket.
    let e = req(
        "other system prompt",
        "what is France's capital city?",
        Some(0.0),
    );
    assert!(matches!(c.lookup(&x, &e).await, CacheLookup::Miss { .. }));
    // Keys without semantic_cache never use the index.
    assert!(matches!(
        c.lookup(&ctx(false, "k1", false), &b).await,
        CacheLookup::Miss { .. }
    ));
}

#[tokio::test]
async fn semantic_bucket_capacity_evicts_oldest_through_the_cache() {
    let mut cfg = CacheConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.semantic.embedding_model = Some("embed".into());
    cfg.semantic.max_entries_per_bucket = 1;
    let c = Cache::new(&cfg, None);
    let x = ctx(true, "k1", false);
    let france = req("sys", "capital of France?", Some(0.0));
    let spain = req("sys", "capital of Spain?", Some(0.0));
    for r in [&france, &spain] {
        assert!(matches!(c.lookup(&x, r).await, CacheLookup::Miss { .. }));
        c.store(&x, r, resp("x")).await;
    }
    // Paraphrase of the evicted entry misses; the newest entry is still served.
    let paraphrase = req("sys", "what is France's capital city?", Some(0.0));
    assert!(matches!(
        c.lookup(&x, &paraphrase).await,
        CacheLookup::Miss { .. }
    ));
    assert!(matches!(
        c.lookup(&x, &spain).await,
        CacheLookup::Hit { .. }
    ));
}

#[test]
fn semantic_backend_config_parses_and_redis_without_url_falls_back() {
    let cfg: CacheConfig = toml::from_str("enabled = true\nsemantic_backend = \"redis\"").unwrap();
    assert_eq!(cfg.semantic_backend, SemanticBackend::Redis);
    let cfg: CacheConfig = toml::from_str("enabled = true").unwrap();
    assert_eq!(cfg.semantic_backend, SemanticBackend::Memory);
    // no URL: must not panic, silently degrades to the in-memory index
    let mut cfg = CacheConfig {
        enabled: true,
        semantic_backend: SemanticBackend::Redis,
        ..Default::default()
    };
    cfg.semantic.embedding_model = Some("embed".into());
    let _ = Cache::new(&cfg, None);
}
