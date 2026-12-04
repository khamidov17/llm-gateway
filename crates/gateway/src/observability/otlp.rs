//! Minimal OTLP/HTTP (JSON) trace exporter.
//!
//! Trace and span ids are derived from the gateway request id, so the attempt
//! spans, the root span and the `traceparent` sent upstream agree without any
//! shared state between the router and the telemetry sink.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

fn digest(parts: &[&str]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    h.finalize().into()
}

pub fn trace_id(request_id: &str) -> String {
    hex::encode(&digest(&["trace", request_id])[..16])
}
pub fn attempt_span_id(request_id: &str, attempt: u32) -> String {
    hex::encode(&digest(&["attempt", request_id, &attempt.to_string()])[..8])
}
pub fn root_span_id(request_id: &str) -> String {
    hex::encode(&digest(&["root", request_id])[..8])
}
pub fn traceparent(request_id: &str, attempt: u32) -> String {
    format!(
        "00-{}-{}-01",
        trace_id(request_id),
        attempt_span_id(request_id, attempt)
    )
}

pub fn attr(k: &str, v: impl Into<AttrValue>) -> Value {
    match v.into() {
        AttrValue::S(s) => json!({"key": k, "value": {"stringValue": s}}),
        AttrValue::I(i) => json!({"key": k, "value": {"intValue": i.to_string()}}),
        AttrValue::F(f) => json!({"key": k, "value": {"doubleValue": f}}),
    }
}
pub enum AttrValue {
    S(String),
    I(i64),
    F(f64),
}
impl From<&str> for AttrValue {
    fn from(s: &str) -> Self {
        Self::S(s.into())
    }
}
impl From<String> for AttrValue {
    fn from(s: String) -> Self {
        Self::S(s)
    }
}
impl From<i64> for AttrValue {
    fn from(i: i64) -> Self {
        Self::I(i)
    }
}
impl From<u64> for AttrValue {
    fn from(i: u64) -> Self {
        Self::I(i as i64)
    }
}
impl From<f64> for AttrValue {
    fn from(f: f64) -> Self {
        Self::F(f)
    }
}

pub struct Span {
    pub trace_id: String,
    pub span_id: String,
    pub parent: Option<String>,
    pub name: String,
    /// 2 = server, 3 = client.
    pub kind: u8,
    pub duration: Duration,
    pub attrs: Vec<Value>,
    pub error: bool,
}

impl Span {
    fn to_json(&self, end: SystemTime) -> Value {
        let nanos = |t: SystemTime| {
            t.duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        };
        let start = end.checked_sub(self.duration).unwrap_or(end);
        json!({
            "traceId": self.trace_id,
            "spanId": self.span_id,
            "parentSpanId": self.parent.clone().unwrap_or_default(),
            "name": self.name,
            "kind": self.kind,
            "startTimeUnixNano": nanos(start).to_string(),
            "endTimeUnixNano": nanos(end).to_string(),
            "attributes": self.attrs,
            "status": {"code": if self.error { 2 } else { 1 }},
        })
    }
}

#[derive(Clone)]
pub struct Exporter {
    tx: mpsc::Sender<(Span, SystemTime)>,
}

impl Exporter {
    /// Spawns the batching task. Requires a running tokio runtime.
    pub fn spawn(endpoint: &str, service: &str) -> Self {
        let base = endpoint.trim_end_matches('/');
        let url = if base.ends_with("/v1/traces") {
            base.to_string()
        } else {
            format!("{base}/v1/traces")
        };
        let service = service.to_string();
        let (tx, mut rx) = mpsc::channel::<(Span, SystemTime)>(8192);
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            let mut buf: Vec<Value> = Vec::new();
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    m = rx.recv() => match m {
                        Some((s, end)) => { buf.push(s.to_json(end)); if buf.len() < 256 { continue; } }
                        None => break,
                    },
                    _ = tick.tick() => {}
                }
                if buf.is_empty() {
                    continue;
                }
                let body = json!({"resourceSpans":[{
                    "resource":{"attributes":[attr("service.name", service.as_str())]},
                    "scopeSpans":[{"scope":{"name":"llm-gateway"},"spans":std::mem::take(&mut buf)}]
                }]});
                if let Err(e) = client
                    .post(&url)
                    .json(&body)
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                {
                    tracing::debug!(error = %e, "otlp export failed");
                }
            }
        });
        Self { tx }
    }

    /// Queues a span that ends now; drops it if the queue is full.
    pub fn emit(&self, span: Span) {
        let _ = self.tx.try_send((span, SystemTime::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_well_formed() {
        let tp = traceparent("req-1", 2);
        assert_eq!(tp, traceparent("req-1", 2));
        assert_ne!(tp, traceparent("req-1", 3));
        let parts: Vec<&str> = tp.split('-').collect();
        assert_eq!(
            (parts[0], parts[1].len(), parts[2].len(), parts[3]),
            ("00", 32, 16, "01")
        );
        assert_eq!(parts[1], trace_id("req-1"));
        assert_eq!(parts[2], attempt_span_id("req-1", 2));
    }
}
