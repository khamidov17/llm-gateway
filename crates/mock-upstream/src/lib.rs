//! OpenAI-format mock upstream with configurable latency, streaming rate and
//! failure injection. Used by integration tests and the benchmark.

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MockConfig {
    /// Delay before the response (non-stream) or the first chunk (stream).
    pub latency_ms: u64,
    /// Streaming rate; 0 means no delay between chunks.
    pub tokens_per_sec: u64,
    /// Number of content tokens produced.
    pub stream_tokens: u64,
    /// Fraction (0..1) of requests answered with a 500.
    pub error_rate: f64,
    /// Fraction (0..1) of requests answered with a 429.
    pub rate_limit_rate: f64,
    /// Retry-After seconds sent with injected 429s.
    pub retry_after_secs: u64,
    /// Fail the next N requests with `fail_status` (deterministic, for tests).
    pub fail_next: u64,
    pub fail_status: u16,
    /// Fail every request with `fail_status` while true.
    pub always_fail: bool,
    /// Name echoed in responses (`system_fingerprint`) to identify instances.
    pub name: String,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            latency_ms: 0,
            tokens_per_sec: 0,
            stream_tokens: 50,
            error_rate: 0.0,
            rate_limit_rate: 0.0,
            retry_after_secs: 1,
            fail_next: 0,
            fail_status: 500,
            always_fail: false,
            name: "mock".into(),
        }
    }
}

#[derive(Default)]
struct Counters {
    requests: AtomicU64,
    chat_requests: AtomicU64,
    streams_started: AtomicU64,
    streams_completed: AtomicU64,
    streams_cancelled: AtomicU64,
    failures_injected: AtomicU64,
}

pub struct Mock {
    cfg: Mutex<MockConfig>,
    counters: Counters,
    last_headers: Mutex<Vec<(String, String)>>,
}

pub type Shared = Arc<Mock>;

impl Mock {
    pub fn new(cfg: MockConfig) -> Shared {
        Arc::new(Self {
            cfg: Mutex::new(cfg),
            counters: Counters::default(),
            last_headers: Mutex::new(vec![]),
        })
    }
}

pub fn router(mock: Shared) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/models", get(models))
        .route("/healthz", get(|| async { "ok" }))
        .route("/control", get(get_cfg).post(set_cfg))
        .route("/control/stats", get(stats))
        .with_state(mock)
}

/// Bind to `addr` (use port 0 for random) and serve in the background.
pub async fn spawn(cfg: MockConfig, addr: SocketAddr) -> anyhow::Result<(SocketAddr, Shared)> {
    let mock = Mock::new(cfg);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;
    let app = router(mock.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((local, mock))
}

impl Mock {
    pub fn set_config(&self, f: impl FnOnce(&mut MockConfig)) {
        f(&mut self.cfg.lock());
    }
    pub fn stats(&self) -> Value {
        let c = &self.counters;
        json!({
            "requests": c.requests.load(Ordering::Relaxed),
            "chat_requests": c.chat_requests.load(Ordering::Relaxed),
            "streams_started": c.streams_started.load(Ordering::Relaxed),
            "streams_completed": c.streams_completed.load(Ordering::Relaxed),
            "streams_cancelled": c.streams_cancelled.load(Ordering::Relaxed),
            "failures_injected": c.failures_injected.load(Ordering::Relaxed),
        })
    }
    pub fn chat_requests(&self) -> u64 {
        self.counters.chat_requests.load(Ordering::Relaxed)
    }
    pub fn streams_cancelled(&self) -> u64 {
        self.counters.streams_cancelled.load(Ordering::Relaxed)
    }
    pub fn streams_completed(&self) -> u64 {
        self.counters.streams_completed.load(Ordering::Relaxed)
    }
    pub fn last_header(&self, name: &str) -> Option<String> {
        self.last_headers
            .lock()
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }
}

async fn get_cfg(State(m): State<Shared>) -> Json<MockConfig> {
    Json(m.cfg.lock().clone())
}

async fn set_cfg(State(m): State<Shared>, Json(cfg): Json<MockConfig>) -> Json<MockConfig> {
    *m.cfg.lock() = cfg.clone();
    Json(cfg)
}

async fn stats(State(m): State<Shared>) -> Json<Value> {
    Json(m.stats())
}

async fn models() -> Json<Value> {
    Json(json!({"object":"list","data":[{"id":"mock-model","object":"model","owned_by":"mock"}]}))
}

/// Decide whether this request should be failed; returns the failure response.
fn inject_failure(m: &Mock) -> Option<Response> {
    let mut cfg = m.cfg.lock();
    let mut rng = rand::thread_rng();
    let mut status = None;
    if cfg.always_fail {
        status = Some(cfg.fail_status);
    } else if cfg.fail_next > 0 {
        cfg.fail_next -= 1;
        status = Some(cfg.fail_status);
    } else if rng.gen::<f64>() < cfg.rate_limit_rate {
        status = Some(429);
    } else if rng.gen::<f64>() < cfg.error_rate {
        status = Some(500);
    }
    let status = status?;
    m.counters.failures_injected.fetch_add(1, Ordering::Relaxed);
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = (
        code,
        Json(json!({"error":{"message":"injected failure","type":"mock_error","code":status}})),
    )
        .into_response();
    if status == 429 {
        if let Ok(v) = HeaderValue::from_str(&cfg.retry_after_secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    Some(resp)
}

fn record_headers(m: &Mock, headers: &HeaderMap) {
    let mut v = m.last_headers.lock();
    v.clear();
    for (k, val) in headers {
        if let Ok(s) = val.to_str() {
            v.push((k.as_str().to_string(), s.to_string()));
        }
    }
}

fn word(i: u64) -> String {
    format!("tok{} ", i)
}

struct CancelGuard {
    mock: Shared,
    done: bool,
}
impl Drop for CancelGuard {
    fn drop(&mut self) {
        let c = if self.done {
            &self.mock.counters.streams_completed
        } else {
            &self.mock.counters.streams_cancelled
        };
        c.fetch_add(1, Ordering::Relaxed);
    }
}

async fn chat(State(m): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    m.counters.requests.fetch_add(1, Ordering::Relaxed);
    m.counters.chat_requests.fetch_add(1, Ordering::Relaxed);
    record_headers(&m, &headers);
    let cfg = m.cfg.lock().clone();
    if let Some(r) = inject_failure(&m) {
        return r;
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("mock-model")
        .to_string();
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let max = body
        .get("max_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(u64::MAX);
    let n = cfg.stream_tokens.min(max);
    let prompt_tokens: u64 = body
        .get("messages")
        .map(|v| (v.to_string().len() as u64 / 4).max(1))
        .unwrap_or(1);
    let id = format!(
        "chatcmpl-mock-{}",
        m.counters.requests.load(Ordering::Relaxed)
    );
    let created = 1_700_000_000u64;
    if cfg.latency_ms > 0 {
        tokio::time::sleep(Duration::from_millis(cfg.latency_ms)).await;
    }
    if !stream {
        let text: String = (0..n).map(word).collect();
        return Json(json!({
            "id": id, "object": "chat.completion", "created": created, "model": model,
            "system_fingerprint": cfg.name,
            "choices": [{"index":0,"message":{"role":"assistant","content":text.trim_end()},"finish_reason":"stop"}],
            "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": n, "total_tokens": prompt_tokens + n}
        }))
        .into_response();
    }
    let include_usage = body
        .pointer("/stream_options/include_usage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    m.counters.streams_started.fetch_add(1, Ordering::Relaxed);
    let interval = 1_000_000u64
        .checked_div(cfg.tokens_per_sec)
        .map(Duration::from_micros);
    let mock = m.clone();
    let stream = async_stream::stream! {
        let mut guard = CancelGuard { mock, done: false };
        let chunk = |delta: Value, fin: Value| {
            format!("data: {}\n\n", json!({"id":id,"object":"chat.completion.chunk","created":created,"model":model,
                "choices":[{"index":0,"delta":delta,"finish_reason":fin}]}))
        };
        yield Ok::<_, std::convert::Infallible>(chunk(json!({"role":"assistant","content":""}), Value::Null));
        for i in 0..n {
            if let Some(d) = interval { tokio::time::sleep(d).await; }
            yield Ok(chunk(json!({"content": word(i)}), Value::Null));
        }
        yield Ok(chunk(json!({}), json!("stop")));
        if include_usage {
            yield Ok(format!("data: {}\n\n", json!({"id":id,"object":"chat.completion.chunk","created":created,"model":model,
                "choices":[],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":n,"total_tokens":prompt_tokens+n}})));
        }
        yield Ok("data: [DONE]\n\n".to_string());
        guard.done = true;
    };
    let mut resp = Response::new(axum::body::Body::from_stream(stream));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

async fn embeddings(
    State(m): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    m.counters.requests.fetch_add(1, Ordering::Relaxed);
    record_headers(&m, &headers);
    if let Some(r) = inject_failure(&m) {
        return r;
    }
    let inputs: Vec<String> = match body.get("input") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_string())
            .collect(),
        _ => vec![],
    };
    // Deterministic bag-of-bytes embedding so equal texts embed equally.
    let data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mut v = vec![0f32; 16];
            for (j, b) in s.bytes().enumerate() {
                v[(b as usize + j) % 16] += 1.0;
            }
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1.0);
            let v: Vec<f32> = v.into_iter().map(|x| x / norm).collect();
            json!({"object":"embedding","index":i,"embedding":v})
        })
        .collect();
    let toks: u64 = inputs.iter().map(|s| s.len() as u64 / 4 + 1).sum();
    Json(json!({"object":"list","data":data,"model":body.get("model").cloned().unwrap_or(json!("mock-embed")),
        "usage":{"prompt_tokens":toks,"total_tokens":toks}}))
    .into_response()
}
