//! Upstream providers. Each provider translates the OpenAI chat format to and
//! from its native API. Streaming responses are exposed as a stream of
//! OpenAI-format chunk JSON strings.

pub mod anthropic;
pub mod gemini;
pub mod openai;

use crate::config::{resolve_secret, ProviderConfig, ProviderKind};
use crate::error::GatewayError;
use crate::sse::{SseEvent, SseParser};
use crate::types::ChatRequest;
use async_trait::async_trait;
use axum::http::HeaderMap;
use futures::stream::BoxStream;
use futures::StreamExt;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Each item is one OpenAI `chat.completion.chunk` as JSON text.
pub type ChunkStream = BoxStream<'static, Result<String, UpstreamError>>;

pub enum UpstreamBody {
    Complete(Value),
    Stream(ChunkStream),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Timeout,
    Connect,
    Status,
    /// Malformed or truncated upstream payload.
    Protocol,
}

#[derive(Debug, Clone)]
pub struct UpstreamError {
    pub kind: ErrorKind,
    pub status: Option<u16>,
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl UpstreamError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn status(status: u16, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Status,
            status: Some(status),
            message: message.into(),
            retry_after: None,
        }
    }

    /// Worth retrying (and counting against the circuit breaker unless 429).
    pub fn retryable(&self) -> bool {
        match self.kind {
            ErrorKind::Timeout | ErrorKind::Connect | ErrorKind::Protocol => true,
            ErrorKind::Status => matches!(self.status, Some(429 | 408 | 409 | 500..=599)),
        }
    }

    /// Should this error count towards opening the breaker (429 does not).
    pub fn counts_against_breaker(&self) -> bool {
        self.retryable() && self.status != Some(429)
    }

    pub fn label(&self) -> &'static str {
        match (self.kind, self.status) {
            (ErrorKind::Timeout, _) => "timeout",
            (ErrorKind::Connect, _) => "connect",
            (ErrorKind::Protocol, _) => "protocol",
            (_, Some(429)) => "rate_limited",
            (_, Some(s)) if s >= 500 => "server_error",
            _ => "client_error",
        }
    }

    pub fn into_gateway(self) -> GatewayError {
        match self.kind {
            ErrorKind::Timeout => GatewayError::Timeout,
            _ => GatewayError::Upstream {
                status: self.status.unwrap_or(502),
                message: self.message,
                retry_after: self.retry_after,
            },
        }
    }
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

pub struct Call<'a> {
    /// Upstream model name.
    pub model: &'a str,
    pub req: &'a ChatRequest,
    /// Extra headers (trace context).
    pub headers: HeaderMap,
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn kind(&self) -> ProviderKind;
    async fn chat(&self, call: &Call<'_>) -> Result<UpstreamBody, UpstreamError>;
    async fn embeddings(
        &self,
        model: &str,
        body: &Value,
        headers: HeaderMap,
    ) -> Result<Value, UpstreamError>;
}

pub fn build(
    name: &str,
    cfg: &ProviderConfig,
    http: reqwest::Client,
) -> anyhow::Result<Arc<dyn Provider>> {
    let key = cfg
        .api_key
        .as_deref()
        .and_then(resolve_secret)
        .or_else(|| {
            cfg.api_key_env
                .as_deref()
                .and_then(|e| std::env::var(e).ok())
        })
        .filter(|k| !k.is_empty());
    if key.is_none() && cfg.kind != ProviderKind::Openai {
        tracing::warn!(
            provider = name,
            "no API key configured; upstream calls will likely fail"
        );
    }
    let common = Common {
        name: name.to_string(),
        base_url: cfg.base_url.trim_end_matches('/').to_string(),
        api_key: key,
        headers: cfg.headers.clone(),
        http,
    };
    Ok(match cfg.kind {
        ProviderKind::Openai => Arc::new(openai::OpenAi { c: common }),
        ProviderKind::Anthropic => Arc::new(anthropic::Anthropic { c: common }),
        ProviderKind::Gemini => Arc::new(gemini::Gemini { c: common }),
    })
}

pub(crate) struct Common {
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: std::collections::BTreeMap<String, String>,
    pub http: reqwest::Client,
}

impl Common {
    pub fn post(&self, path: &str, extra: &HeaderMap) -> reqwest::RequestBuilder {
        let mut rb = self.http.post(format!("{}{}", self.base_url, path));
        for (k, v) in &self.headers {
            rb = rb.header(k, v);
        }
        for (k, v) in extra {
            rb = rb.header(k, v);
        }
        rb
    }
}

pub(crate) fn map_reqwest(e: reqwest::Error) -> UpstreamError {
    if e.is_timeout() {
        UpstreamError::new(ErrorKind::Timeout, "upstream request timed out")
    } else if e.is_connect() {
        UpstreamError::new(ErrorKind::Connect, format!("connection error: {e}"))
    } else if e.is_body() || e.is_decode() {
        UpstreamError::new(ErrorKind::Protocol, format!("upstream body error: {e}"))
    } else {
        UpstreamError::new(ErrorKind::Connect, format!("upstream request failed: {e}"))
    }
}

/// Parse `Retry-After` (seconds) or `retry-after-ms`.
pub fn parse_retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(ms) = h
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
    {
        return Some(Duration::from_millis(ms.max(0.0) as u64));
    }
    let v = h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    v.parse::<f64>()
        .ok()
        .map(|s| Duration::from_secs_f64(s.max(0.0)))
}

/// Send and turn non-2xx statuses into `UpstreamError`s.
pub(crate) async fn send(rb: reqwest::RequestBuilder) -> Result<reqwest::Response, UpstreamError> {
    let resp = rb.send().await.map_err(map_reqwest)?;
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers());
    let text = resp.text().await.unwrap_or_default();
    let message = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| text.chars().take(300).collect());
    Err(UpstreamError {
        kind: ErrorKind::Status,
        status: Some(status),
        message,
        retry_after,
    })
}

/// Turns upstream SSE events into OpenAI chunk strings.
pub(crate) trait Translator: Send + 'static {
    fn push(&mut self, ev: &SseEvent) -> Result<Vec<String>, UpstreamError>;
    /// Called once at the end of the upstream stream.
    fn finish(&mut self) -> Vec<String>;
    fn is_done(&self) -> bool {
        false
    }
}

pub(crate) fn translate_stream<T: Translator>(resp: reqwest::Response, mut t: T) -> ChunkStream {
    let mut bytes = resp.bytes_stream();
    Box::pin(async_stream::stream! {
        let mut parser = SseParser::new();
        'outer: while let Some(item) = bytes.next().await {
            let chunk = match item {
                Ok(c) => c,
                Err(e) => { yield Err(map_reqwest(e)); return; }
            };
            for ev in parser.push(&chunk) {
                match t.push(&ev) {
                    Ok(out) => { for s in out { yield Ok(s); } }
                    Err(e) => { yield Err(e); return; }
                }
                if t.is_done() { break 'outer; }
            }
        }
        for s in t.finish() { yield Ok(s); }
    })
}

/// Build an OpenAI `chat.completion.chunk`.
pub(crate) fn chunk(
    id: &str,
    model: &str,
    created: u64,
    delta: Value,
    finish: Option<&str>,
) -> String {
    serde_json::json!({
        "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    })
    .to_string()
}

pub(crate) fn usage_chunk(
    id: &str,
    model: &str,
    created: u64,
    usage: crate::types::Usage,
) -> String {
    serde_json::json!({
        "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
        "choices": [], "usage": usage.to_value(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryability() {
        assert!(UpstreamError::status(503, "x").retryable());
        assert!(UpstreamError::status(429, "x").retryable());
        assert!(!UpstreamError::status(429, "x").counts_against_breaker());
        assert!(!UpstreamError::status(400, "x").retryable());
        assert!(UpstreamError::new(ErrorKind::Timeout, "t").counts_against_breaker());
    }

    #[test]
    fn retry_after_parsing() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "2".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(2)));
        h.insert("retry-after-ms", "250".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(250)));
    }
}
