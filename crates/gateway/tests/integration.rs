mod common;
use common::*;
use mock_upstream::MockConfig;
use serde_json::{json, Value};

#[tokio::test]
async fn chat_roundtrip_and_headers() {
    let (base, _m) = mock(MockConfig {
        stream_tokens: 5,
        ..Default::default()
    })
    .await;
    let gw = gateway(&format!(
        "{}\n[models.fast]\n[[models.fast.targets]]\nprovider = \"m\"\nmodel = \"mock-model\"\n",
        provider_toml("m", &base)
    ))
    .await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw.chat(&key, msg("hello")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-gateway-provider"], "m");
    assert_eq!(r.headers()["x-gateway-cache"], "miss");
    assert!(r.headers().contains_key("x-gateway-request-id"));
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v["choices"][0]["message"]["content"],
        "tok0 tok1 tok2 tok3 tok4"
    );
}

#[tokio::test]
async fn rejects_bad_key_and_unknown_model() {
    let (base, _m) = mock(MockConfig::default()).await;
    let gw = gateway(&format!(
        "{}\n[models.fast]\n[[models.fast.targets]]\nprovider = \"m\"\nmodel = \"x\"\n",
        provider_toml("m", &base)
    ))
    .await;
    let r = gw.chat("sk-nope", msg("x")).await;
    assert_eq!(r.status(), 401);
    assert_eq!(
        r.json::<Value>().await.unwrap()["error"]["type"],
        "authentication_error"
    );
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw
        .chat(
            &key,
            json!({"model":"nope","messages":[{"role":"user","content":"x"}]}),
        )
        .await;
    assert_eq!(r.status(), 404);
}

use llm_gateway::pipeline::Pipeline;
use std::time::{Duration, Instant};

const FAST_ROUTING: &str = "[routing]\nmax_attempts_per_target = 1\nbase_backoff_ms = 10\n";

fn counts(v: &Value) -> Vec<u64> {
    v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["requests"].as_u64().unwrap())
        .collect()
}

#[tokio::test]
async fn failover_to_next_target() {
    let (a, ma) = mock(MockConfig {
        always_fail: true,
        ..Default::default()
    })
    .await;
    let (b, mb) = mock(MockConfig::default()).await;
    let gw = gateway(&alias_toml(&[("a", &a), ("b", &b)], FAST_ROUTING)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw.chat(&key, msg("hi")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-gateway-provider"], "b");
    assert_eq!(ma.chat_requests(), 1);
    assert_eq!(mb.chat_requests(), 1);
}

#[tokio::test]
async fn retries_honour_retry_after() {
    let (a, ma) = mock(MockConfig {
        fail_next: 1,
        fail_status: 429,
        retry_after_secs: 1,
        ..Default::default()
    })
    .await;
    let gw = gateway(&alias_toml(
        &[("a", &a)],
        "[routing]\nmax_attempts_per_target = 2\nbase_backoff_ms = 10\n",
    ))
    .await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let t = Instant::now();
    let r = gw.chat(&key, msg("hi")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(ma.chat_requests(), 2);
    assert!(
        t.elapsed() >= Duration::from_millis(950),
        "waited only {:?}",
        t.elapsed()
    );
}

#[tokio::test]
async fn long_retry_after_fails_over_instead_of_waiting() {
    let (a, _ma) = mock(MockConfig {
        always_fail: true,
        fail_status: 429,
        retry_after_secs: 30,
        ..Default::default()
    })
    .await;
    let (b, _mb) = mock(MockConfig::default()).await;
    let gw = gateway(&alias_toml(
        &[("a", &a), ("b", &b)],
        "[routing]\nmax_attempts_per_target = 3\n",
    ))
    .await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let t = Instant::now();
    let r = gw.chat(&key, msg("hi")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-gateway-provider"], "b");
    assert!(t.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn non_retryable_client_error_passes_through() {
    let (a, ma) = mock(MockConfig {
        fail_next: 1,
        fail_status: 400,
        ..Default::default()
    })
    .await;
    let (b, mb) = mock(MockConfig::default()).await;
    let gw = gateway(&alias_toml(&[("a", &a), ("b", &b)], "")).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw.chat(&key, msg("hi")).await;
    assert_eq!(r.status(), 400);
    assert_eq!(ma.chat_requests(), 1);
    assert_eq!(mb.chat_requests(), 0);
}

#[tokio::test]
async fn all_targets_failing_gives_502() {
    let (a, _ma) = mock(MockConfig {
        always_fail: true,
        ..Default::default()
    })
    .await;
    let gw = gateway(&alias_toml(&[("a", &a)], FAST_ROUTING)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw.chat(&key, msg("hi")).await;
    assert_eq!(r.status(), 502);
    assert_eq!(
        r.json::<Value>().await.unwrap()["error"]["type"],
        "upstream_error"
    );
}

#[tokio::test]
async fn breaker_opens_then_half_opens_and_recovers() {
    let (a, ma) = mock(MockConfig {
        always_fail: true,
        ..Default::default()
    })
    .await;
    let (b, _mb) = mock(MockConfig::default()).await;
    let routing = "[routing]\nmax_attempts_per_target = 1\n[routing.breaker]\nmin_requests = 2\nopen_ms = 400\n";
    let gw = gateway(&alias_toml(&[("a", &a), ("b", &b)], routing)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    for _ in 0..2 {
        assert_eq!(gw.chat(&key, msg("x")).await.status(), 200);
    }
    assert_eq!(ma.chat_requests(), 2);
    // Breaker is open: target a is skipped without being called.
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 200);
    assert_eq!(ma.chat_requests(), 2);
    let h = gw.admin_get("/admin/health/providers").await;
    let pa = h["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "a")
        .unwrap()
        .clone();
    assert_eq!(pa["breaker"], "open");
    // After the open period a probe goes through; it succeeds and closes the breaker.
    tokio::time::sleep(Duration::from_millis(450)).await;
    ma.set_config(|c| c.always_fail = false);
    let r = gw.chat(&key, msg("x")).await;
    assert_eq!(r.headers()["x-gateway-provider"], "a");
    let h = gw.admin_get("/admin/health/providers").await;
    let pa = h["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "a")
        .unwrap()
        .clone();
    assert_eq!(pa["breaker"], "closed");
}

#[tokio::test]
async fn all_breakers_open_still_tries_least_recently_opened() {
    // panic mode: with every target open, the request still goes upstream
    let (a, ma) = mock(MockConfig {
        always_fail: true,
        ..Default::default()
    })
    .await;
    let routing = "[routing]\nmax_attempts_per_target = 1\n[routing.breaker]\nmin_requests = 1\nopen_ms = 60000\n";
    let gw = gateway(&alias_toml(&[("a", &a)], routing)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 502);
    assert_eq!(breaker_state(&gw, "a").await, "open");
    // still reaches the (failing) upstream instead of failing fast with 503
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 502);
    assert_eq!(ma.chat_requests(), 2);
    // the target recovers while the breaker is still open: panic mode finds out
    ma.set_config(|c| c.always_fail = false);
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 200);
    assert_eq!(breaker_state(&gw, "a").await, "closed");
}

#[tokio::test]
async fn panic_mode_disabled_fails_fast_with_503() {
    let (a, ma) = mock(MockConfig {
        always_fail: true,
        ..Default::default()
    })
    .await;
    let routing = "[routing]\nmax_attempts_per_target = 1\n[routing.breaker]\nmin_requests = 1\nopen_ms = 60000\npanic_mode = false\n";
    let gw = gateway(&alias_toml(&[("a", &a)], routing)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 502);
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 503);
    assert_eq!(ma.chat_requests(), 1);
}

#[tokio::test]
async fn panic_mode_picks_target_opened_longest_ago() {
    let (a, ma) = mock(MockConfig {
        always_fail: true,
        ..Default::default()
    })
    .await;
    let (b, mb) = mock(MockConfig {
        always_fail: true,
        ..Default::default()
    })
    .await;
    let routing = "[routing]\nmax_attempts_per_target = 1\n[routing.breaker]\nmin_requests = 1\nopen_ms = 60000\n";
    let gw = gateway(&alias_toml(&[("a", &a), ("b", &b)], routing)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    // request 1 fails on a then b: a opens first, b second
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 502);
    assert_eq!(breaker_state(&gw, "a").await, "open");
    assert_eq!(breaker_state(&gw, "b").await, "open");
    let (ca, cb) = (ma.chat_requests(), mb.chat_requests());
    assert_eq!((ca, cb), (1, 1));
    // both open: the panic attempt goes to a only (opened first)
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 502);
    assert_eq!((ma.chat_requests(), mb.chat_requests()), (2, 1));
}

#[tokio::test]
async fn small_error_burst_on_single_target_does_not_open_breaker() {
    // The old "5 consecutive failures" rule would have opened here and failed
    // everything for open_ms; 5 failures out of 35 requests are 14%.
    let (a, ma) = mock(MockConfig::default()).await;
    let routing = "[routing]\nmax_attempts_per_target = 1\n";
    let gw = gateway(&alias_toml(&[("a", &a)], routing)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    for _ in 0..30 {
        assert_eq!(gw.chat(&key, msg("x")).await.status(), 200);
    }
    ma.set_config(|c| c.fail_next = 5);
    for _ in 0..5 {
        assert_eq!(gw.chat(&key, msg("x")).await.status(), 502);
    }
    assert_eq!(breaker_state(&gw, "a").await, "closed");
    for _ in 0..5 {
        assert_eq!(gw.chat(&key, msg("x")).await.status(), 200);
    }
}

#[tokio::test]
async fn connect_error_burst_on_single_target_recovers_without_outage() {
    // Reserve a port with nothing listening: every connect is refused.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    let base = format!("http://{addr}/v1");
    let routing = "[routing]\nmax_attempts_per_target = 1\n";
    let gw = gateway(&alias_toml(&[("a", &base)], routing)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    // default breaker: 20 requests at 100% failures open it
    for _ in 0..20 {
        assert_eq!(gw.chat(&key, msg("x")).await.status(), 502);
    }
    assert_eq!(breaker_state(&gw, "a").await, "open");
    // the upstream comes up; the breaker is still open (30 s) but panic mode
    // sends the next request through, so there is no 30 s outage.
    let (bound, _m) = mock_upstream::spawn(MockConfig::default(), addr)
        .await
        .expect("rebind the reserved port");
    assert_eq!(bound, addr);
    let r = gw.chat(&key, msg("x")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(breaker_state(&gw, "a").await, "closed");
}

async fn breaker_state(gw: &Gateway, provider: &str) -> String {
    let h = gw.admin_get("/admin/health/providers").await;
    h["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == provider)
        .unwrap()["breaker"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn first_token_timeout_fails_over() {
    let (a, _ma) = mock(MockConfig {
        latency_ms: 800,
        ..Default::default()
    })
    .await;
    let (b, _mb) = mock(MockConfig::default()).await;
    let mut toml = alias_toml(&[("a", &a), ("b", &b)], FAST_ROUTING);
    toml = toml.replacen(
        "priority = 1\n",
        "priority = 1\nfirst_token_timeout_ms = 100\ntimeout_ms = 100\n",
        1,
    );
    let gw = gateway(&toml).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    for stream in [false, true] {
        let mut body = msg("x");
        body["stream"] = json!(stream);
        let r = gw.chat(&key, body).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["x-gateway-provider"], "b");
    }
}

#[tokio::test]
async fn stream_passthrough_and_failover_before_first_byte() {
    let (a, _ma) = mock(MockConfig {
        always_fail: true,
        ..Default::default()
    })
    .await;
    let (b, _mb) = mock(MockConfig {
        stream_tokens: 5,
        ..Default::default()
    })
    .await;
    let gw = gateway(&alias_toml(&[("a", &a), ("b", &b)], FAST_ROUTING)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let mut body = msg("x");
    body["stream"] = json!(true);
    let r = gw.chat(&key, body.clone()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    assert_eq!(r.headers()["x-gateway-provider"], "b");
    let p = sse_payloads(r).await;
    assert_eq!(p.last().map(String::as_str), Some("[DONE]"));
    let content = p.iter().filter(|d| d.contains("\"content\":\"tok")).count();
    assert_eq!(content, 5);
    assert!(
        !p.iter().any(|d| d.contains("\"usage\"")),
        "usage chunk must be hidden unless requested"
    );
    body["stream_options"] = json!({"include_usage": true});
    let r = gw.chat(&key, body).await;
    let p = sse_payloads(r).await;
    assert!(p.iter().any(|d| d.contains("\"usage\"")));
    // streamed requests are accounted in the log with real usage
    let ok = eventually(|| async {
        let v = gw.admin_get("/admin/requests?limit=10").await;
        v["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["stream"] == true && r["output_tokens"] == 5)
            .count()
            == 2
    })
    .await;
    assert!(ok, "streamed requests not logged with usage");
}

#[tokio::test]
async fn client_disconnect_cancels_upstream() {
    let (a, ma) = mock(MockConfig {
        tokens_per_sec: 20,
        stream_tokens: 100,
        ..Default::default()
    })
    .await;
    let gw = gateway(&alias_toml(&[("a", &a)], FAST_ROUTING)).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let mut body = msg("x");
    body["stream"] = json!(true);
    let mut r = gw.chat(&key, body).await;
    let first = r.chunk().await.unwrap();
    assert!(first.is_some());
    drop(r);
    assert!(
        eventually(|| async { ma.streams_cancelled() == 1 }).await,
        "upstream stream was not cancelled"
    );
    assert_eq!(ma.streams_completed(), 0);
    let ok = eventually(|| async {
        let v = gw.admin_get("/admin/requests?limit=5").await;
        v["rows"][0]["status"] == 499
    })
    .await;
    assert!(ok, "cancelled request should be logged as 499");
}

#[tokio::test]
async fn rate_limit_rpm_returns_429_with_retry_after() {
    let (a, ma) = mock(MockConfig::default()).await;
    let gw = gateway(&alias_toml(&[("a", &a)], "")).await;
    let key = gw.create_key(json!({"name": "t", "rpm": 2})).await;
    let r1 = gw.chat(&key, msg("x")).await;
    assert_eq!(r1.status(), 200);
    assert_eq!(r1.headers()["x-ratelimit-limit-requests"], "2");
    assert_eq!(r1.headers()["x-ratelimit-remaining-requests"], "1");
    assert_eq!(gw.chat(&key, msg("x")).await.status(), 200);
    let r3 = gw.chat(&key, msg("x")).await;
    assert_eq!(r3.status(), 429);
    assert!(r3.headers().contains_key("retry-after"));
    assert_eq!(
        r3.json::<Value>().await.unwrap()["error"]["code"],
        "requests_per_minute_exceeded"
    );
    assert_eq!(ma.chat_requests(), 2);
}

#[tokio::test]
async fn rate_limit_tpm_blocks_large_requests() {
    let (a, ma) = mock(MockConfig::default()).await;
    let gw = gateway(&alias_toml(&[("a", &a)], "")).await;
    let key = gw.create_key(json!({"name": "t", "tpm": 100})).await;
    let big = "word ".repeat(150);
    assert_eq!(gw.chat(&key, msg(&big)).await.status(), 200); // oversize admitted at full bucket
    let r = gw.chat(&key, msg(&big)).await;
    assert_eq!(r.status(), 429);
    assert_eq!(
        r.json::<Value>().await.unwrap()["error"]["code"],
        "tokens_per_minute_exceeded"
    );
    assert_eq!(ma.chat_requests(), 1);
}

#[tokio::test]
async fn budget_exhaustion_returns_402() {
    let dir = std::env::temp_dir().join(format!("gw-pricing-{}.toml", std::process::id()));
    std::fs::write(
        &dir,
        "[models.\"mock-model\"]\ninput_per_mtok = 1000.0\noutput_per_mtok = 1000.0\n",
    )
    .unwrap();
    let (a, ma) = mock(MockConfig::default()).await;
    let gw = gateway_opts(
        &format!("pricing_file = {:?}", dir.display().to_string()),
        &alias_toml(&[("a", &a)], ""),
        Pipeline::noop(),
    )
    .await;
    let key = gw
        .create_key(json!({"name": "t", "monthly_budget_usd": 0.08}))
        .await;
    let mut body = msg("x");
    body["max_tokens"] = json!(50);
    let r = gw.chat(&key, body.clone()).await;
    assert_eq!(r.status(), 200);
    let cost: f64 = r.headers()["x-gateway-cost-usd"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(cost > 0.04 && cost < 0.08, "cost {cost}");
    let r = gw.chat(&key, body).await;
    assert_eq!(r.status(), 402);
    assert_eq!(
        r.json::<Value>().await.unwrap()["error"]["type"],
        "budget_exceeded"
    );
    assert_eq!(ma.chat_requests(), 1);
    let keys = gw.admin_get("/admin/keys").await;
    assert!(keys["data"][0]["spent_this_month_usd"].as_f64().unwrap() > 0.04);
    let _ = std::fs::remove_file(dir);
}

/// Pricing file at $1000 per million tokens (one milli-dollar per token) for both models.
fn pricing_file(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("gw-pricing-{tag}-{}.toml", std::process::id()));
    std::fs::write(
        &p,
        "[models.\"gpt-4o-mini\"]\ninput_per_mtok = 1000.0\noutput_per_mtok = 1000.0\n\
         [models.\"mock-model\"]\ninput_per_mtok = 1000.0\noutput_per_mtok = 1000.0\n",
    )
    .unwrap();
    p
}

#[tokio::test]
async fn concurrent_requests_cannot_overspend_the_budget() {
    let pricing = pricing_file("conc");
    let (a, ma) = mock(MockConfig {
        latency_ms: 300,
        stream_tokens: 4,
        ..Default::default()
    })
    .await;
    let toml = alias_toml(&[("a", &a)], "").replace("mock-model", "gpt-4o-mini");
    let gw = gateway_opts(
        &format!("pricing_file = {:?}", pricing.display().to_string()),
        &toml,
        Pipeline::noop(),
    )
    .await;
    // Reservation per call: 9 exact input tokens + 40 max output tokens = 49 milli-USD x 1 = $0.049.
    // $0.12 fits two reservations but not three.
    let key = gw
        .create_key(json!({"name": "t", "monthly_budget_usd": 0.12}))
        .await;
    let mut body = msg("hello world");
    body["model"] = json!("fast");
    body["max_tokens"] = json!(40);
    let gw = std::sync::Arc::new(gw);
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let (gw, key, body) = (gw.clone(), key.clone(), body.clone());
        tasks.push(tokio::spawn(async move {
            gw.chat(&key, body).await.status().as_u16()
        }));
    }
    let mut statuses = Vec::new();
    for t in tasks {
        statuses.push(t.await.unwrap());
    }
    // All 8 overlapped inside the 300 ms upstream latency: exactly two were admitted.
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        2,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|s| **s == 402).count(),
        6,
        "{statuses:?}"
    );
    assert_eq!(ma.chat_requests(), 2);
    // Settling refunded the unused part of each reservation (actual use was
    // about 14 milli-USD, not 49): three more sequential calls still fit.
    for _ in 0..3 {
        assert_eq!(gw.chat(&key, body.clone()).await.status(), 200);
    }
    let _ = std::fs::remove_file(pricing);
}

#[tokio::test]
async fn openai_models_are_reserved_with_exact_input_tokens() {
    let pricing = pricing_file("exact");
    let (a, ma) = mock(MockConfig {
        stream_tokens: 4,
        ..Default::default()
    })
    .await;
    // 200 tokens of input for gpt-4o-mini ("hello" then " hello" x199); characters / 4
    // would say about 300. Reservation = 3 + 1 + 200 + 3 + 10 = 217 tokens = $0.217
    // exactly; the heuristic gives about $0.31. Budget $0.25 separates them.
    let text = "hello ".repeat(200);
    let text = text.trim_end();
    let mut results = Vec::new();
    for upstream in ["gpt-4o-mini", "mock-model"] {
        let toml = alias_toml(&[("a", &a)], "").replace("mock-model", upstream);
        let gw = gateway_opts(
            &format!("pricing_file = {:?}", pricing.display().to_string()),
            &toml,
            Pipeline::noop(),
        )
        .await;
        let key = gw
            .create_key(json!({"name": "t", "monthly_budget_usd": 0.25}))
            .await;
        let mut body = msg(text);
        body["max_tokens"] = json!(10);
        results.push(gw.chat(&key, body).await.status().as_u16());
    }
    assert_eq!(results, vec![200, 402]);
    assert_eq!(ma.chat_requests(), 1);
    let _ = std::fs::remove_file(pricing);
}

#[tokio::test]
async fn key_policies_allowed_models_and_max_tokens() {
    let (a, _ma) = mock(MockConfig::default()).await;
    let gw = gateway(&alias_toml(&[("a", &a)], "")).await;
    let denied = gw
        .create_key(json!({"name": "d", "allowed_models": ["other"]}))
        .await;
    assert_eq!(gw.chat(&denied, msg("x")).await.status(), 403);
    let capped = gw.create_key(json!({"name": "c", "max_tokens": 3})).await;
    let v: Value = gw.chat(&capped, msg("x")).await.json().await.unwrap();
    assert_eq!(v["usage"]["completion_tokens"], 3);
    let models: Value = gw
        .http
        .get(format!("{}/v1/models", gw.base))
        .bearer_auth(&capped)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["data"][0]["id"], "fast");
}

#[tokio::test]
async fn exact_cache_hit_and_streamed_replay() {
    use llm_gateway::cache::CacheConfig;
    let (a, ma) = mock(MockConfig {
        stream_tokens: 30,
        ..Default::default()
    })
    .await;
    let cache = llm_gateway::cache::build(
        &CacheConfig {
            enabled: true,
            ..Default::default()
        },
        None,
    );
    let pipeline = Pipeline {
        cache,
        ..Pipeline::noop()
    };
    let gw = gateway_with(&alias_toml(&[("a", &a)], ""), pipeline).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let mut body = msg("cache me");
    body["temperature"] = json!(0);
    let r1 = gw.chat(&key, body.clone()).await;
    assert_eq!(r1.headers()["x-gateway-cache"], "miss");
    let v1: Value = r1.json().await.unwrap();
    let r2 = gw.chat(&key, body.clone()).await;
    assert_eq!(r2.headers()["x-gateway-cache"], "hit");
    assert_eq!(r2.headers()["x-gateway-cost-usd"], "0.000000");
    let v2: Value = r2.json().await.unwrap();
    assert_eq!(
        v1["choices"][0]["message"]["content"],
        v2["choices"][0]["message"]["content"]
    );
    assert_eq!(ma.chat_requests(), 1);
    // streamed replay of the same entry
    let mut sbody = body.clone();
    sbody["stream"] = json!(true);
    let r3 = gw.chat(&key, sbody).await;
    assert_eq!(r3.headers()["x-gateway-cache"], "hit");
    assert_eq!(r3.headers()["content-type"], "text/event-stream");
    let p = sse_payloads(r3).await;
    assert_eq!(p.last().map(String::as_str), Some("[DONE]"));
    let text: String = p
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_string)
        })
        .collect();
    assert_eq!(
        text,
        v1["choices"][0]["message"]["content"].as_str().unwrap()
    );
    assert_eq!(ma.chat_requests(), 1);
    // a streamed miss populates the cache for non-stream requests
    let mut other = msg("another prompt");
    other["temperature"] = json!(0);
    other["stream"] = json!(true);
    let _ = sse_payloads(gw.chat(&key, other.clone()).await).await;
    other["stream"] = json!(false);
    assert!(
        eventually(|| async {
            gw.chat(&key, other.clone()).await.headers()["x-gateway-cache"] == "hit"
        })
        .await
    );
}

#[tokio::test]
async fn admin_keys_api_and_usage() {
    let (a, _ma) = mock(MockConfig::default()).await;
    let gw = gateway(&alias_toml(&[("a", &a)], "")).await;
    // admin auth
    let r = gw
        .http
        .get(format!("{}/admin/keys", gw.base))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = gw
        .http
        .get(format!("{}/admin/keys", gw.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let created: Value = gw
        .http
        .post(format!("{}/admin/keys", gw.base))
        .bearer_auth(ADMIN)
        .json(&json!({"name": "team-a", "team": "a", "rpm": 100, "monthly_budget_usd": 5.0}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let secret = created["key"].as_str().unwrap().to_string();
    assert!(secret.starts_with("sk-gw-"));
    let id = created["id"].as_str().unwrap().to_string();
    let list = gw.admin_get("/admin/keys").await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert!(
        list["data"][0].get("key").is_none(),
        "secret must not be listed"
    );
    assert_eq!(gw.chat(&secret, msg("x")).await.status(), 200);
    assert_eq!(gw.chat(&secret, msg("y")).await.status(), 200);
    assert!(
        eventually(|| async {
            counts(&gw.admin_get("/admin/usage?group_by=key").await) == vec![2]
        })
        .await
    );
    let by_model = gw.admin_get("/admin/usage?group_by=model").await;
    assert_eq!(by_model["rows"][0]["name"], "fast");
    assert!(by_model["rows"][0]["p95_ms"].is_number());
    let by_time = gw.admin_get("/admin/usage?group_by=time&bucket=3600").await;
    assert!(by_time["rows"][0]["bucket"].is_string());
    let reqs = gw.admin_get("/admin/requests?limit=1").await;
    assert_eq!(reqs["rows"].as_array().unwrap().len(), 1);
    assert_eq!(reqs["rows"][0]["key"], "team-a");
    assert_eq!(reqs["rows"][0]["prompt"], "y");
    // revoke
    let r = gw
        .http
        .delete(format!("{}/admin/keys/{id}", gw.base))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(gw.chat(&secret, msg("x")).await.status(), 401);
    let r = gw
        .http
        .delete(format!("{}/admin/keys/{id}", gw.base))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn embeddings_and_health_endpoints() {
    let (a, _ma) = mock(MockConfig::default()).await;
    let toml = format!(
        "{}[models.embed]\n[[models.embed.targets]]\nprovider = \"a\"\nmodel = \"mock-embed\"\n",
        provider_toml("a", &a)
    );
    let gw = gateway(&toml).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw
        .http
        .post(format!("{}/v1/embeddings", gw.base))
        .bearer_auth(&key)
        .json(&json!({"model": "embed", "input": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["data"][0]["embedding"].as_array().unwrap().len(), 16);
    let h = gw
        .http
        .get(format!("{}/healthz", gw.base))
        .send()
        .await
        .unwrap();
    assert_eq!(h.status(), 200);
    let m = gw
        .http
        .get(format!("{}/metrics", gw.base))
        .send()
        .await
        .unwrap();
    assert_eq!(m.status(), 404); // noop telemetry exposes no metrics
}

#[tokio::test]
async fn oversized_body_is_rejected() {
    let (a, _ma) = mock(MockConfig::default()).await;
    let gw = gateway_opts(
        "pricing_file = \"/nonexistent\"\nmax_body_bytes = 2048",
        &alias_toml(&[("a", &a)], ""),
        Pipeline::noop(),
    )
    .await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw.chat(&key, msg(&"x".repeat(5000))).await;
    assert_eq!(r.status(), 413);
}
