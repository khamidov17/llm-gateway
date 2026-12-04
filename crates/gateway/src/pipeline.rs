//! Request pipeline hook points.
//!
//! The request handler calls, in order: `Pipeline::before_upstream` (guardrails
//! then cache lookup), the upstream call (router), `Pipeline::after_response`
//! (cache store, telemetry), and `Pipeline::tap_stream_chunk` for every
//! streamed chunk. Cache, guardrails and telemetry are traits with no-op
//! implementations; modules `cache`, `guardrails` and `observability` provide
//! the real ones via their `build` / `init` functions.

use crate::error::GatewayError;
use crate::keys::VirtualKey;
use crate::types::{ChatRequest, Usage};
use async_trait::async_trait;
use axum::http::HeaderMap;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Computes embeddings through a configured gateway target (for the semantic cache).
#[async_trait]
pub trait Embedder: Send + Sync {
    async fn embed(&self, model: &str, input: &str) -> Result<Vec<f32>, GatewayError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheKind {
    Exact,
    Semantic,
}

impl CacheKind {
    pub fn header_value(self) -> &'static str {
        match self {
            Self::Exact => "hit",
            Self::Semantic => "semantic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheStatus {
    #[default]
    Miss,
    Hit,
    Semantic,
    Bypass,
}

impl CacheStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Miss | Self::Bypass => "miss",
            Self::Hit => "hit",
            Self::Semantic => "semantic",
        }
    }
}

/// Per-request state shared by all hooks.
pub struct RequestContext {
    pub request_id: String,
    pub started: Instant,
    pub key: Arc<VirtualKey>,
    /// Model name as requested by the client (alias).
    pub model: String,
    pub stream: bool,
    /// Incoming request headers (e.g. `x-gateway-cache: force`).
    pub headers: HeaderMap,
    /// Tags such as `prompt_injection`, added by guardrails; stored in the request log.
    pub flags: Vec<String>,
    pub cache_status: CacheStatus,
    pub embedder: Arc<dyn Embedder>,
}

/// A complete (non-streaming) chat completion that can be cached and replayed.
#[derive(Debug, Clone)]
pub struct CachedResponse {
    /// Full `chat.completion` JSON body.
    pub body: Value,
    pub provider: String,
    pub model: String,
    pub usage: Usage,
}

pub enum CacheLookup {
    Hit {
        entry: CachedResponse,
        kind: CacheKind,
    },
    /// Not cached; `cacheable` says whether the response should be stored afterwards.
    Miss { cacheable: bool },
}

#[async_trait]
pub trait CacheStore: Send + Sync {
    async fn lookup(&self, ctx: &RequestContext, req: &ChatRequest) -> CacheLookup;
    async fn store(&self, ctx: &RequestContext, req: &ChatRequest, entry: CachedResponse);
}

#[async_trait]
pub trait Guardrail: Send + Sync {
    fn name(&self) -> &'static str;
    /// May mutate the request (e.g. redact upstream), tag `ctx.flags`, or reject.
    async fn check_request(
        &self,
        ctx: &mut RequestContext,
        req: &mut ChatRequest,
    ) -> Result<(), GatewayError>;
    /// Redact text before it is written to logs or the request log.
    fn redact(&self, text: &str) -> String {
        text.to_string()
    }
}

#[derive(Debug, Clone)]
pub struct AttemptEvent {
    pub request_id: String,
    pub provider: String,
    pub model: String,
    pub attempt: u32,
    pub duration: Duration,
    /// Upstream HTTP status when known.
    pub status: Option<u16>,
    pub error_kind: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub struct RequestEvent {
    pub request_id: String,
    pub key_id: String,
    pub key_name: String,
    pub model: String,
    pub provider: String,
    pub upstream_model: String,
    pub status: u16,
    pub stream: bool,
    pub latency: Duration,
    pub ttft: Option<Duration>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub cache: CacheStatus,
    pub error_type: Option<String>,
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

impl BreakerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
    }
    /// Numeric gauge value: 0 closed, 1 half-open, 2 open.
    pub fn gauge(self) -> f64 {
        match self {
            Self::Closed => 0.0,
            Self::HalfOpen => 1.0,
            Self::Open => 2.0,
        }
    }
}

/// Observability sink. All methods have no-op defaults.
pub trait Telemetry: Send + Sync {
    fn attempt_finished(&self, _ev: &AttemptEvent) {}
    fn request_finished(&self, _ev: &RequestEvent) {}
    fn breaker_changed(&self, _target: &str, _state: BreakerState) {}
    fn rate_limited(&self, _key: &str, _kind: &'static str) {}
    /// Inject W3C `traceparent` (and friends) into upstream request headers.
    fn inject_trace_headers(&self, _headers: &mut HeaderMap) {}
    /// Per-attempt variant (called by the router for each upstream attempt).
    fn inject_trace_headers_for(&self, _request_id: &str, _attempt: u32, headers: &mut HeaderMap) {
        self.inject_trace_headers(headers);
    }
    /// Prometheus text exposition for `/metrics`, if metrics are enabled.
    fn render_metrics(&self) -> Option<String> {
        None
    }
}

pub struct NoopTelemetry;
impl Telemetry for NoopTelemetry {}

pub struct NoopCache;
#[async_trait]
impl CacheStore for NoopCache {
    async fn lookup(&self, _ctx: &RequestContext, _req: &ChatRequest) -> CacheLookup {
        CacheLookup::Miss { cacheable: false }
    }
    async fn store(&self, _ctx: &RequestContext, _req: &ChatRequest, _entry: CachedResponse) {}
}

pub enum BeforeOutcome {
    Continue,
    CacheHit {
        entry: CachedResponse,
        kind: CacheKind,
    },
}

#[derive(Clone)]
pub struct Pipeline {
    pub cache: Arc<dyn CacheStore>,
    pub guardrails: Vec<Arc<dyn Guardrail>>,
    pub telemetry: Arc<dyn Telemetry>,
}

impl Pipeline {
    pub fn noop() -> Self {
        Self {
            cache: Arc::new(NoopCache),
            guardrails: vec![],
            telemetry: Arc::new(NoopTelemetry),
        }
    }

    /// Hook point 1: guardrails, then cache lookup. Sets `ctx.cache_status`.
    /// Returns the cache `cacheable` decision through `Ok((outcome, cacheable))`.
    pub async fn before_upstream(
        &self,
        ctx: &mut RequestContext,
        req: &mut ChatRequest,
    ) -> Result<(BeforeOutcome, bool), GatewayError> {
        for g in &self.guardrails {
            g.check_request(ctx, req).await?;
        }
        match self.cache.lookup(ctx, req).await {
            CacheLookup::Hit { entry, kind } => {
                ctx.cache_status = match kind {
                    CacheKind::Exact => CacheStatus::Hit,
                    CacheKind::Semantic => CacheStatus::Semantic,
                };
                Ok((BeforeOutcome::CacheHit { entry, kind }, false))
            }
            CacheLookup::Miss { cacheable } => Ok((BeforeOutcome::Continue, cacheable)),
        }
    }

    /// Hook point 2: after a full response (streamed or not) has been produced.
    /// `cache_entry` is `Some` only when the lookup said the response is cacheable.
    pub async fn after_response(
        &self,
        ctx: &RequestContext,
        req: &ChatRequest,
        cache_entry: Option<CachedResponse>,
        event: &RequestEvent,
    ) {
        if let Some(entry) = cache_entry {
            self.cache.store(ctx, req, entry).await;
        }
        self.telemetry.request_finished(event);
    }

    /// Hook point 3: every chunk (raw JSON text) forwarded to a streaming client.
    pub fn tap_stream_chunk(&self, _ctx: &RequestContext, _chunk: &str) {}

    pub fn redact(&self, text: &str) -> String {
        self.guardrails
            .iter()
            .fold(text.to_string(), |t, g| g.redact(&t))
    }
}
