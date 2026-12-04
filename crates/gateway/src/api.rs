//! Client-facing OpenAI-compatible endpoints.

use crate::budget::Reservation;
use crate::error::GatewayError;
use crate::keys::VirtualKey;
use crate::pipeline::{BeforeOutcome, CacheStatus, CachedResponse, RequestContext, RequestEvent};
use crate::providers::UpstreamBody;
use crate::router::{Estimate, Route};
use crate::state::AppState;
use crate::store::RequestRecord;
use crate::tokens::Method;
use crate::types::{unix_now, ChatRequest, EmbeddingsRequest, Usage};
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::StreamExt;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

type St = State<Arc<AppState>>;

fn new_request_id() -> String {
    format!("req_{}", uuid::Uuid::new_v4().simple())
}

fn now_ms() -> i64 {
    crate::timeutil::now_ms()
}

#[derive(Default, Clone, Copy)]
struct RateInfo {
    rpm: Option<(u64, f64)>,
    tpm: Option<(u64, f64)>,
}

fn set(h: &mut HeaderMap, name: &'static str, v: &str) {
    if let Ok(v) = HeaderValue::from_str(v) {
        h.insert(HeaderName::from_static(name), v);
    }
}

fn gw_headers(
    h: &mut HeaderMap,
    rid: &str,
    provider: &str,
    model: &str,
    cache: &str,
    cost: Option<f64>,
    rl: &RateInfo,
) {
    set(h, "x-gateway-request-id", rid);
    if !provider.is_empty() {
        set(h, "x-gateway-provider", provider);
    }
    if !model.is_empty() {
        set(h, "x-gateway-model", model);
    }
    set(h, "x-gateway-cache", cache);
    if let Some(c) = cost {
        set(h, "x-gateway-cost-usd", &format!("{c:.6}"));
    }
    if let Some((l, r)) = rl.rpm {
        set(h, "x-ratelimit-limit-requests", &l.to_string());
        set(
            h,
            "x-ratelimit-remaining-requests",
            &(r.max(0.0) as u64).to_string(),
        );
    }
    if let Some((l, r)) = rl.tpm {
        set(h, "x-ratelimit-limit-tokens", &l.to_string());
        set(
            h,
            "x-ratelimit-remaining-tokens",
            &(r.max(0.0) as u64).to_string(),
        );
    }
}

/// What we know about a request when it fails before or during upstream handling.
#[derive(Default)]
struct Trace {
    model: String,
    stream: bool,
    flags: Vec<String>,
    preview: String,
}

fn log_record(st: &AppState, key: &VirtualKey, rid: &str, ev: &RequestEvent, preview: String) {
    let rec = RequestRecord {
        id: rid.to_string(),
        ts: now_ms(),
        key_id: key.id.clone(),
        key_name: key.name.clone(),
        model: ev.model.clone(),
        provider: ev.provider.clone(),
        upstream_model: ev.upstream_model.clone(),
        status: ev.status,
        stream: ev.stream,
        latency_ms: ev.latency.as_millis() as u64,
        ttft_ms: ev.ttft.map(|d| d.as_millis() as u64),
        input_tokens: ev.input_tokens,
        output_tokens: ev.output_tokens,
        cost_usd: ev.cost_usd,
        cache: ev.cache.as_str().to_string(),
        error_type: ev.error_type.clone(),
        flags: ev.flags.join(","),
        prompt_preview: preview,
    };
    if st.log_tx.try_send(rec).is_err() {
        tracing::warn!("request log queue full; dropping record");
    }
}

fn preview_of(st: &AppState, req: &ChatRequest) -> String {
    let text = req.last_user_text().unwrap_or_default();
    let clipped: String = text.chars().take(300).collect();
    st.pipeline.redact(&clipped)
}

fn error_event(
    rid: &str,
    key: &VirtualKey,
    trace: &Trace,
    started: Instant,
    e: &GatewayError,
) -> RequestEvent {
    RequestEvent {
        request_id: rid.to_string(),
        key_id: key.id.clone(),
        key_name: key.name.clone(),
        model: trace.model.clone(),
        provider: String::new(),
        upstream_model: String::new(),
        status: e.status().as_u16(),
        stream: trace.stream,
        latency: started.elapsed(),
        ttft: None,
        input_tokens: 0,
        output_tokens: 0,
        cost_usd: 0.0,
        cache: CacheStatus::Miss,
        error_type: Some(e.error_type().to_string()),
        flags: trace.flags.clone(),
    }
}

fn error_response(rid: &str, e: GatewayError) -> Response {
    let mut resp = e.into_response();
    set(resp.headers_mut(), "x-gateway-request-id", rid);
    resp
}

/// Prompts larger than this are tokenized on the blocking pool so a huge body
/// cannot stall the async workers.
const INLINE_TOKENIZE_MAX_BYTES: usize = 16 * 1024;

async fn estimate_reservation(route: &Arc<Route>, req: &ChatRequest, out: u64) -> Estimate {
    let size = req.estimate_input_tokens() as usize * 4;
    if size <= INLINE_TOKENIZE_MAX_BYTES {
        return route.estimate_reservation(req, out);
    }
    let (route2, req2) = (route.clone(), req.clone());
    match tokio::task::spawn_blocking(move || route2.estimate_reservation(&req2, out)).await {
        Ok(e) => e,
        Err(_) => Estimate {
            usd: route.estimate_cost(Usage::new(req.estimate_input_tokens(), out)),
            input_tokens: req.estimate_input_tokens(),
            method: Method::Heuristic,
        },
    }
}

/// Everything needed to account for a finished (or aborted) upstream call.
struct SettleInfo {
    ctx: RequestContext,
    req: ChatRequest,
    key: Arc<VirtualKey>,
    reservation: Reservation,
    tpm: Option<(String, u64, u64)>,
    provider: String,
    upstream_model: String,
    est_input: u64,
    cacheable: bool,
    trace_preview: String,
}

struct Outcome {
    status: u16,
    usage: Usage,
    ttft: Option<Duration>,
    error_type: Option<String>,
    /// Full completion JSON when it may be cached.
    cache_body: Option<Value>,
}

async fn settle(st: Arc<AppState>, info: SettleInfo, out: Outcome) -> f64 {
    let cost = st
        .pricing
        .cost_usd(&info.provider, &info.upstream_model, out.usage);
    st.budgets.settle(&info.key.id, info.reservation, cost);
    if let Some((name, cap, charged)) = &info.tpm {
        let delta = *charged as i64 - out.usage.total_tokens as i64;
        st.limiter.adjust(name, *cap, delta).await;
    }
    let ev = RequestEvent {
        request_id: info.ctx.request_id.clone(),
        key_id: info.key.id.clone(),
        key_name: info.key.name.clone(),
        model: info.ctx.model.clone(),
        provider: info.provider.clone(),
        upstream_model: info.upstream_model.clone(),
        status: out.status,
        stream: info.ctx.stream,
        latency: info.ctx.started.elapsed(),
        ttft: out.ttft,
        input_tokens: out.usage.prompt_tokens,
        output_tokens: out.usage.completion_tokens,
        cost_usd: cost,
        cache: info.ctx.cache_status,
        error_type: out.error_type.clone(),
        flags: info.ctx.flags.clone(),
    };
    let entry = if info.cacheable && out.status == 200 {
        out.cache_body.map(|body| CachedResponse {
            body,
            provider: info.provider.clone(),
            model: info.upstream_model.clone(),
            usage: out.usage,
        })
    } else {
        None
    };
    st.pipeline
        .after_response(&info.ctx, &info.req, entry, &ev)
        .await;
    log_record(
        &st,
        &info.key,
        &info.ctx.request_id,
        &ev,
        info.trace_preview,
    );
    cost
}

pub async fn chat_completions(State(st): St, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let rid = new_request_id();
    let started = Instant::now();
    let key = match st.keys.authenticate(&parts.headers) {
        Ok(k) => k,
        Err(e) => return error_response(&rid, e),
    };
    let bytes = match axum::body::to_bytes(body, st.cfg.server.max_body_bytes).await {
        Ok(b) => b,
        Err(_) => return error_response(&rid, GatewayError::PayloadTooLarge),
    };
    let mut trace = Trace::default();
    match chat_inner(
        &st,
        key.clone(),
        parts.headers,
        bytes,
        &rid,
        started,
        &mut trace,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let ev = error_event(&rid, &key, &trace, started, &e);
            st.pipeline.telemetry.request_finished(&ev);
            log_record(&st, &key, &rid, &ev, trace.preview.clone());
            error_response(&rid, e)
        }
    }
}

async fn chat_inner(
    st: &Arc<AppState>,
    key: Arc<VirtualKey>,
    headers: HeaderMap,
    bytes: Bytes,
    rid: &str,
    started: Instant,
    trace: &mut Trace,
) -> Result<Response, GatewayError> {
    let mut req: ChatRequest = serde_json::from_slice(&bytes)
        .map_err(|e| GatewayError::BadRequest(format!("invalid request body: {e}")))?;
    trace.model = req.model.clone();
    trace.stream = req.stream;
    if req.messages.is_empty() {
        return Err(GatewayError::BadRequest(
            "`messages` must be a non-empty array".into(),
        ));
    }
    trace.preview = preview_of(st, &req);
    if !key.model_allowed(&req.model) {
        return Err(GatewayError::Forbidden(format!(
            "model `{}` is not allowed for this key",
            req.model
        )));
    }
    if let Some(cap) = key.max_tokens {
        req.clamp_output(cap);
    }
    let route = st
        .router
        .resolve(&req.model)
        .ok_or_else(|| GatewayError::ModelNotFound(req.model.clone()))?;

    let mut rl = RateInfo::default();
    if let Some(rpm) = key.rpm {
        let d = st
            .limiter
            .try_take(&format!("{}:rpm", key.id), rpm, 1)
            .await;
        rl.rpm = Some((rpm, d.remaining));
        if !d.allowed {
            st.pipeline.telemetry.rate_limited(&key.name, "requests");
            return Err(GatewayError::RateLimited {
                kind: "requests",
                retry_after: d.retry_after,
            });
        }
    }

    let mut ctx = RequestContext {
        request_id: rid.to_string(),
        started,
        key: key.clone(),
        model: req.model.clone(),
        stream: req.stream,
        headers,
        flags: Vec::new(),
        cache_status: CacheStatus::Miss,
        embedder: st.embedder.clone(),
    };
    let before = st.pipeline.before_upstream(&mut ctx, &mut req).await;
    trace.flags = ctx.flags.clone();
    let (outcome, cacheable) = before?;
    let wants_usage = req
        .stream_options
        .as_ref()
        .and_then(|o| o.get("include_usage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let BeforeOutcome::CacheHit { entry, kind } = outcome {
        return Ok(serve_cached(
            st,
            ctx,
            req,
            key,
            entry,
            kind.header_value(),
            rl,
            wants_usage,
        ));
    }

    // Token budget (tokens per minute) and monthly USD budget, both before the call.
    // Input tokens are counted with the target's tokenizer when a budget or token
    // limit needs them (exact for OpenAI-family models, a marked heuristic for the
    // rest); the output is reserved at its upper bound: the request's max_tokens
    // (already clamped to the key's cap), else the configured default.
    let est_out = req
        .output_cap()
        .unwrap_or(st.cfg.server.default_max_output_tokens);
    let est = if key.monthly_budget_usd.is_some() || key.tpm.is_some() {
        estimate_reservation(&route, &req, est_out).await
    } else {
        Estimate {
            usd: 0.0,
            input_tokens: req.estimate_input_tokens(),
            method: Method::Heuristic,
        }
    };
    let est_input = est.input_tokens;
    tracing::debug!(
        input_tokens = est_input,
        count_method = est.method.as_str(),
        reserve_usd = est.usd,
        "pre-call estimate"
    );
    let mut tpm_state = None;
    if let Some(tpm) = key.tpm {
        let charge = est_input + req.output_cap().unwrap_or(0);
        let name = format!("{}:tpm", key.id);
        let d = st.limiter.try_take(&name, tpm, charge).await;
        rl.tpm = Some((tpm, d.remaining));
        if !d.allowed {
            st.pipeline.telemetry.rate_limited(&key.name, "tokens");
            return Err(GatewayError::RateLimited {
                kind: "tokens",
                retry_after: d.retry_after,
            });
        }
        tpm_state = Some((name, tpm, charge.min(tpm)));
    }
    let reservation = match st.budgets.reserve(&key, est.usd, now_ms()).await {
        Ok(r) => r,
        Err(e) => {
            if let Some((n, c, ch)) = &tpm_state {
                st.limiter.adjust(n, *c, *ch as i64).await;
            }
            return Err(e);
        }
    };

    let exec = crate::exec::execute_chat(
        &st.cfg.routing,
        st.pipeline.telemetry.as_ref(),
        rid,
        &route,
        &req,
    )
    .await;
    let done = match exec {
        Ok(d) => d,
        Err(e) => {
            st.budgets.settle(&key.id, reservation, 0.0);
            if let Some((n, c, ch)) = &tpm_state {
                st.limiter.adjust(n, *c, *ch as i64).await;
            }
            return Err(e);
        }
    };
    let target = done.target.clone();
    let info = SettleInfo {
        ctx,
        req: req.clone(),
        key: key.clone(),
        reservation,
        tpm: tpm_state,
        provider: target.provider_name.clone(),
        upstream_model: target.upstream_model.clone(),
        est_input,
        cacheable,
        trace_preview: trace.preview.clone(),
    };
    let cache_hdr = info.ctx.cache_status.as_str();

    match done.value {
        UpstreamBody::Complete(v) => {
            let usage = Usage::from_value(&v).unwrap_or_else(|| {
                let out_chars: usize = v
                    .pointer("/choices/0/message/content")
                    .and_then(Value::as_str)
                    .map(str::len)
                    .unwrap_or(0);
                Usage::new(est_input, (out_chars as u64 / 4).max(1))
            });
            let mut headers = HeaderMap::new();
            let cost = st
                .pricing
                .cost_usd(&info.provider, &info.upstream_model, usage);
            gw_headers(
                &mut headers,
                rid,
                &info.provider,
                &info.upstream_model,
                cache_hdr,
                Some(cost),
                &rl,
            );
            let out = Outcome {
                status: 200,
                usage,
                ttft: Some(done.ttft),
                error_type: None,
                cache_body: info.cacheable.then(|| v.clone()),
            };
            settle(st.clone(), info, out).await;
            let mut resp = Json(v).into_response();
            resp.headers_mut().extend(headers);
            Ok(resp)
        }
        UpstreamBody::Stream(s) => {
            let mut headers = HeaderMap::new();
            gw_headers(
                &mut headers,
                rid,
                &info.provider,
                &info.upstream_model,
                cache_hdr,
                None,
                &rl,
            );
            let guard = StreamGuard::new(st.clone(), info, done.ttft, target);
            let body = Body::from_stream(sse_body(guard, s, wants_usage));
            let mut resp = Response::new(body);
            let h = resp.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            );
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            h.extend(headers);
            Ok(resp)
        }
    }
}

/// Accounts for a streamed response when the stream ends or the client disconnects.
struct StreamGuard {
    st: Arc<AppState>,
    info: Option<SettleInfo>,
    target: Arc<crate::router::Target>,
    ttft: Duration,
    usage: Option<Usage>,
    out_chars: usize,
    text: String,
    finish: Option<String>,
    saw_tools: bool,
    completed: bool,
    error: Option<String>,
    model: Option<String>,
    id: Option<String>,
}

impl StreamGuard {
    fn new(
        st: Arc<AppState>,
        info: SettleInfo,
        ttft: Duration,
        target: Arc<crate::router::Target>,
    ) -> Self {
        Self {
            st,
            info: Some(info),
            target,
            ttft,
            usage: None,
            out_chars: 0,
            text: String::new(),
            finish: None,
            saw_tools: false,
            completed: false,
            error: None,
            model: None,
            id: None,
        }
    }

    /// Inspect one chunk; returns true when it is a usage-only chunk.
    fn observe(&mut self, chunk: &str) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(chunk) else {
            return false;
        };
        if self.id.is_none() {
            self.id = v.get("id").and_then(Value::as_str).map(str::to_string);
            self.model = v.get("model").and_then(Value::as_str).map(str::to_string);
        }
        if let Some(u) = Usage::from_value(&v) {
            self.usage = Some(u);
        }
        let choices = v.get("choices").and_then(Value::as_array);
        if let Some(c) = choices.and_then(|c| c.first()) {
            if let Some(t) = c.pointer("/delta/content").and_then(Value::as_str) {
                self.out_chars += t.len();
                if self.info.as_ref().is_some_and(|i| i.cacheable) {
                    self.text.push_str(t);
                }
            }
            if c.pointer("/delta/tool_calls").is_some() {
                self.saw_tools = true;
            }
            if let Some(f) = c.get("finish_reason").and_then(Value::as_str) {
                self.finish = Some(f.to_string());
            }
        }
        choices.is_some_and(Vec::is_empty) && v.get("usage").is_some()
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let Some(info) = self.info.take() else { return };
        let usage = self
            .usage
            .unwrap_or_else(|| Usage::new(info.est_input, (self.out_chars as u64 / 4).max(1)));
        let (status, error_type) = match (&self.error, self.completed) {
            (Some(_), _) => (502, Some("upstream_error".to_string())),
            (None, false) => (499, Some("client_cancelled".to_string())),
            (None, true) => (200, None),
        };
        if self.error.is_some() {
            self.target
                .breaker
                .on_failure(crate::breaker::Permit::Allowed, Instant::now());
        }
        let cache_body = (info.cacheable && self.completed && !self.saw_tools).then(|| {
            json!({
                "id": self.id.clone().unwrap_or_else(|| format!("chatcmpl-{}", info.ctx.request_id)),
                "object": "chat.completion",
                "created": unix_now(),
                "model": self.model.clone().unwrap_or_else(|| info.upstream_model.clone()),
                "choices": [{"index":0,"message":{"role":"assistant","content":self.text},"finish_reason":self.finish.clone().unwrap_or_else(|| "stop".into())}],
                "usage": usage.to_value(),
            })
        });
        let out = Outcome {
            status,
            usage,
            ttft: Some(self.ttft),
            error_type,
            cache_body,
        };
        let st = self.st.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn(async move {
                    settle(st, info, out).await;
                });
            }
            Err(_) => tracing::warn!("no runtime to settle streamed request"),
        }
    }
}

#[allow(unused_assignments)]
fn sse_body(
    mut guard: StreamGuard,
    mut s: crate::providers::ChunkStream,
    wants_usage: bool,
) -> impl futures::Stream<Item = Result<Bytes, std::convert::Infallible>> {
    async_stream::stream! {
        while let Some(item) = s.next().await {
            match item {
                Ok(chunk) => {
                    let usage_only = guard.observe(&chunk);
                    if let Some(info) = guard.info.as_ref() {
                        st_tap(&guard.st, &info.ctx, &chunk);
                    }
                    if usage_only && !wants_usage {
                        continue;
                    }
                    yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "upstream stream failed mid-flight");
                    let body = json!({"error":{"message": e.message, "type": "upstream_error", "code": "stream_interrupted"}});
                    guard.error = Some(e.message);
                    yield Ok(Bytes::from(format!("data: {body}\n\n")));
                    return;
                }
            }
        }
        guard.completed = true;
        yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
    }
}

fn st_tap(st: &AppState, ctx: &RequestContext, chunk: &str) {
    st.pipeline.tap_stream_chunk(ctx, chunk);
}

/// Split a cached completion into OpenAI stream chunks.
pub fn replay_chunks(body: &Value, include_usage: bool) -> Vec<String> {
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl-cached");
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let created = body
        .get("created")
        .and_then(Value::as_u64)
        .unwrap_or_else(unix_now);
    let msg = body
        .pointer("/choices/0/message")
        .cloned()
        .unwrap_or(Value::Null);
    let finish = body
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let mk = |delta: Value, fin: Option<&str>| {
        json!({"id":id,"object":"chat.completion.chunk","created":created,"model":model,
            "choices":[{"index":0,"delta":delta,"finish_reason":fin}]})
        .to_string()
    };
    let mut out = vec![mk(json!({"role":"assistant","content":""}), None)];
    if let Some(text) = msg.get("content").and_then(Value::as_str) {
        let chars: Vec<char> = text.chars().collect();
        for piece in chars.chunks(24) {
            out.push(mk(
                json!({"content": piece.iter().collect::<String>()}),
                None,
            ));
        }
    }
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        let indexed: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut c = c.clone();
                c["index"] = json!(i);
                c
            })
            .collect();
        out.push(mk(json!({"tool_calls": indexed}), None));
    }
    out.push(mk(json!({}), Some(finish)));
    if include_usage {
        if let Some(u) = body.get("usage") {
            out.push(
                json!({"id":id,"object":"chat.completion.chunk","created":created,"model":model,"choices":[],"usage":u})
                    .to_string(),
            );
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn serve_cached(
    st: &Arc<AppState>,
    ctx: RequestContext,
    req: ChatRequest,
    key: Arc<VirtualKey>,
    entry: CachedResponse,
    cache_hdr: &str,
    rl: RateInfo,
    wants_usage: bool,
) -> Response {
    let ev = RequestEvent {
        request_id: ctx.request_id.clone(),
        key_id: key.id.clone(),
        key_name: key.name.clone(),
        model: ctx.model.clone(),
        provider: entry.provider.clone(),
        upstream_model: entry.model.clone(),
        status: 200,
        stream: ctx.stream,
        latency: ctx.started.elapsed(),
        ttft: Some(ctx.started.elapsed()),
        input_tokens: entry.usage.prompt_tokens,
        output_tokens: entry.usage.completion_tokens,
        cost_usd: 0.0,
        cache: ctx.cache_status,
        error_type: None,
        flags: ctx.flags.clone(),
    };
    let preview = preview_of(st, &req);
    st.pipeline.telemetry.request_finished(&ev);
    log_record(st, &key, &ctx.request_id, &ev, preview);
    let mut headers = HeaderMap::new();
    gw_headers(
        &mut headers,
        &ctx.request_id,
        &entry.provider,
        &entry.model,
        cache_hdr,
        Some(0.0),
        &rl,
    );
    let mut resp = if ctx.stream {
        let chunks = replay_chunks(&entry.body, wants_usage);
        let s = futures::stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok::<_, std::convert::Infallible>(Bytes::from(format!("data: {c}\n\n"))))
                .chain(std::iter::once(Ok(Bytes::from_static(b"data: [DONE]\n\n")))),
        );
        let mut r = Response::new(Body::from_stream(s));
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        r.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        r
    } else {
        Json(entry.body).into_response()
    };
    resp.headers_mut().extend(headers);
    resp
}

pub async fn embeddings(State(st): St, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let rid = new_request_id();
    let started = Instant::now();
    let key = match st.keys.authenticate(&parts.headers) {
        Ok(k) => k,
        Err(e) => return error_response(&rid, e),
    };
    let bytes = match axum::body::to_bytes(body, st.cfg.server.max_body_bytes).await {
        Ok(b) => b,
        Err(_) => return error_response(&rid, GatewayError::PayloadTooLarge),
    };
    let mut trace = Trace::default();
    match embeddings_inner(&st, &key, &bytes, &rid, started, &mut trace).await {
        Ok(r) => r,
        Err(e) => {
            let ev = error_event(&rid, &key, &trace, started, &e);
            st.pipeline.telemetry.request_finished(&ev);
            log_record(&st, &key, &rid, &ev, String::new());
            error_response(&rid, e)
        }
    }
}

async fn embeddings_inner(
    st: &Arc<AppState>,
    key: &Arc<VirtualKey>,
    bytes: &Bytes,
    rid: &str,
    started: Instant,
    trace: &mut Trace,
) -> Result<Response, GatewayError> {
    let req: EmbeddingsRequest = serde_json::from_slice(bytes)
        .map_err(|e| GatewayError::BadRequest(format!("invalid request body: {e}")))?;
    trace.model = req.model.clone();
    if !key.model_allowed(&req.model) {
        return Err(GatewayError::Forbidden(format!(
            "model `{}` is not allowed for this key",
            req.model
        )));
    }
    let route = st
        .router
        .resolve(&req.model)
        .ok_or_else(|| GatewayError::ModelNotFound(req.model.clone()))?;
    let mut rl = RateInfo::default();
    if let Some(rpm) = key.rpm {
        let d = st
            .limiter
            .try_take(&format!("{}:rpm", key.id), rpm, 1)
            .await;
        rl.rpm = Some((rpm, d.remaining));
        if !d.allowed {
            st.pipeline.telemetry.rate_limited(&key.name, "requests");
            return Err(GatewayError::RateLimited {
                kind: "requests",
                retry_after: d.retry_after,
            });
        }
    }
    let reservation = st.budgets.reserve(key, 0.0, now_ms()).await?;
    let body: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    let done = match crate::exec::execute_embeddings(
        &st.cfg.routing,
        st.pipeline.telemetry.as_ref(),
        rid,
        &route,
        &body,
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            st.budgets.settle(&key.id, reservation, 0.0);
            return Err(e);
        }
    };
    let tokens = done
        .value
        .pointer("/usage/prompt_tokens")
        .or_else(|| done.value.pointer("/usage/total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let usage = Usage::new(tokens, 0);
    let t = &done.target;
    let cost = st
        .pricing
        .cost_usd(&t.provider_name, &t.upstream_model, usage);
    st.budgets.settle(&key.id, reservation, cost);
    let ev = RequestEvent {
        request_id: rid.to_string(),
        key_id: key.id.clone(),
        key_name: key.name.clone(),
        model: req.model.clone(),
        provider: t.provider_name.clone(),
        upstream_model: t.upstream_model.clone(),
        status: 200,
        stream: false,
        latency: started.elapsed(),
        ttft: None,
        input_tokens: tokens,
        output_tokens: 0,
        cost_usd: cost,
        cache: CacheStatus::Miss,
        error_type: None,
        flags: vec![],
    };
    st.pipeline.telemetry.request_finished(&ev);
    log_record(st, key, rid, &ev, String::new());
    let mut resp = Json(done.value).into_response();
    gw_headers(
        resp.headers_mut(),
        rid,
        &t.provider_name,
        &t.upstream_model,
        "miss",
        Some(cost),
        &rl,
    );
    Ok(resp)
}

pub async fn models(State(st): St, headers: HeaderMap) -> Response {
    let key = match st.keys.authenticate(&headers) {
        Ok(k) => k,
        Err(e) => return e.into_response(),
    };
    let data: Vec<Value> = st
        .router
        .aliases()
        .into_iter()
        .filter(|a| key.model_allowed(a))
        .map(|a| json!({"id": a, "object": "model", "created": 0, "owned_by": "llm-gateway"}))
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

pub async fn healthz() -> Response {
    (StatusCode::OK, Json(json!({"status": "ok"}))).into_response()
}

pub async fn metrics(State(st): St) -> Response {
    match st.pipeline.telemetry.render_metrics() {
        Some(text) => ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response(),
        None => (StatusCode::NOT_FOUND, "metrics disabled").into_response(),
    }
}

pub async fn not_found() -> Response {
    let mut r = GatewayError::BadRequest("unknown route".into()).into_response();
    *r.status_mut() = StatusCode::NOT_FOUND;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_splits_text_and_adds_usage() {
        let body = json!({"id":"x","model":"m","created":1,"choices":[{"message":{"role":"assistant","content":"a".repeat(50)},"finish_reason":"length"}],
            "usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}});
        let c = replay_chunks(&body, true);
        // role + 3 content pieces (24+24+2) + finish + usage
        assert_eq!(c.len(), 6);
        let last: Value = serde_json::from_str(c.last().unwrap()).unwrap();
        assert_eq!(last["usage"]["total_tokens"], 3);
        let fin: Value = serde_json::from_str(&c[4]).unwrap();
        assert_eq!(fin["choices"][0]["finish_reason"], "length");
        assert_eq!(replay_chunks(&body, false).len(), 5);
    }
}
