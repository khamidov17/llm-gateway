//! Logging, metrics and tracing.
//!
//! * JSON logs via tracing-subscriber.
//! * Prometheus metrics via the `metrics` facade (rendered at `/metrics`).
//! * OTLP/HTTP traces with GenAI semantic-convention attributes, one span per
//!   upstream attempt under a per-request root span, exported when
//!   `OTEL_EXPORTER_OTLP_ENDPOINT` (or `observability.otlp_endpoint`) is set.

mod otlp;

use crate::pipeline::{AttemptEvent, BreakerState, RequestEvent, Telemetry};
use axum::http::{HeaderMap, HeaderValue};
use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use otlp::{attr, Exporter, Span};
use serde::Deserialize;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ObservabilityConfig {
    pub json_logs: bool,
    pub metrics: bool,
    pub service_name: String,
    /// Overrides `OTEL_EXPORTER_OTLP_ENDPOINT` (OTLP/HTTP base URL, e.g. http://jaeger:4318).
    pub otlp_endpoint: Option<String>,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            json_logs: true,
            metrics: true,
            service_name: "llm-gateway".into(),
            otlp_endpoint: None,
        }
    }
}

const BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.2, 0.25, 0.3, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];

fn prometheus() -> PrometheusHandle {
    static H: OnceLock<PrometheusHandle> = OnceLock::new();
    H.get_or_init(|| {
        let recorder = PrometheusBuilder::new()
            .set_buckets(BUCKETS)
            .expect("buckets")
            .build_recorder();
        let handle = recorder.handle();
        // Another recorder may already be installed (tests); rendering still works for ours.
        let _ = metrics::set_global_recorder(recorder);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let h = handle.clone();
            rt.spawn(async move {
                let mut t = tokio::time::interval(std::time::Duration::from_secs(5));
                loop {
                    t.tick().await;
                    h.run_upkeep();
                }
            });
        }
        handle
    })
    .clone()
}

pub fn init(cfg: &ObservabilityConfig) -> Arc<dyn Telemetry> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let b = tracing_subscriber::fmt().with_env_filter(filter);
    // Ignore the error when a subscriber is already installed (tests).
    let _ = if cfg.json_logs {
        b.json().try_init()
    } else {
        b.try_init()
    };

    let endpoint = cfg
        .otlp_endpoint
        .clone()
        .or_else(|| std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok())
        .filter(|s| !s.is_empty());
    let exporter = match (&endpoint, tokio::runtime::Handle::try_current()) {
        (Some(e), Ok(_)) => {
            tracing::info!(endpoint = %e, "OTLP trace export enabled");
            Some(Exporter::spawn(e, &cfg.service_name))
        }
        (Some(_), Err(_)) => {
            tracing::warn!("OTLP endpoint set but no tokio runtime; tracing disabled");
            None
        }
        _ => None,
    };
    Arc::new(Obs {
        prom: cfg.metrics.then(prometheus),
        exporter,
    })
}

struct Obs {
    prom: Option<PrometheusHandle>,
    exporter: Option<Exporter>,
}

impl Telemetry for Obs {
    fn attempt_finished(&self, ev: &AttemptEvent) {
        let status = ev
            .status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "error".into());
        counter!("llm_gateway_upstream_attempts_total", "provider" => ev.provider.clone(), "status" => status.clone()).increment(1);
        histogram!("llm_gateway_upstream_duration_seconds", "provider" => ev.provider.clone())
            .record(ev.duration.as_secs_f64());
        if let Some(x) = &self.exporter {
            let mut attrs = vec![
                attr("gen_ai.system", ev.provider.as_str()),
                attr("gen_ai.operation.name", "chat"),
                attr("gen_ai.request.model", ev.model.as_str()),
                attr("gateway.attempt", ev.attempt as u64),
                attr("gateway.request_id", ev.request_id.as_str()),
            ];
            if let Some(s) = ev.status {
                attrs.push(attr("http.response.status_code", s as u64));
            }
            if let Some(k) = ev.error_kind {
                attrs.push(attr("error.type", k));
            }
            x.emit(Span {
                trace_id: otlp::trace_id(&ev.request_id),
                span_id: otlp::attempt_span_id(&ev.request_id, ev.attempt),
                parent: Some(otlp::root_span_id(&ev.request_id)),
                name: format!("chat {}", ev.model),
                kind: 3,
                duration: ev.duration,
                attrs,
                error: ev.error_kind.is_some() || ev.status.is_some_and(|s| s >= 400),
            });
        }
    }

    fn request_finished(&self, ev: &RequestEvent) {
        let status = ev.status.to_string();
        let cache = ev.cache.as_str();
        counter!("llm_gateway_requests_total", "model" => ev.model.clone(), "provider" => ev.provider.clone(), "status" => status.clone(), "cache" => cache).increment(1);
        histogram!("llm_gateway_request_duration_seconds", "model" => ev.model.clone(), "stream" => ev.stream.to_string()).record(ev.latency.as_secs_f64());
        if let Some(t) = ev.ttft {
            histogram!("llm_gateway_ttft_seconds", "model" => ev.model.clone())
                .record(t.as_secs_f64());
        }
        if let Some(e) = &ev.error_type {
            counter!("llm_gateway_errors_total", "type" => e.clone()).increment(1);
        }
        counter!("llm_gateway_tokens_total", "model" => ev.model.clone(), "direction" => "input")
            .increment(ev.input_tokens);
        counter!("llm_gateway_tokens_total", "model" => ev.model.clone(), "direction" => "output")
            .increment(ev.output_tokens);
        if ev.cost_usd > 0.0 {
            counter!("llm_gateway_cost_micro_usd_total", "model" => ev.model.clone())
                .increment((ev.cost_usd * 1e6).round() as u64);
        }
        let kind = match ev.cache {
            crate::pipeline::CacheStatus::Hit => "exact",
            crate::pipeline::CacheStatus::Semantic => "semantic",
            _ => "miss",
        };
        counter!("llm_gateway_cache_requests_total", "kind" => kind).increment(1);
        for f in &ev.flags {
            counter!("llm_gateway_guardrail_events_total", "kind" => f.clone()).increment(1);
        }
        tracing::info!(
            target: "request",
            request_id = %ev.request_id, key = %ev.key_name, model = %ev.model, provider = %ev.provider,
            status = ev.status, stream = ev.stream, latency_ms = ev.latency.as_millis() as u64,
            ttft_ms = ev.ttft.map(|t| t.as_millis() as u64), input_tokens = ev.input_tokens,
            output_tokens = ev.output_tokens, cost_usd = ev.cost_usd, cache = cache,
            error = ev.error_type.as_deref(), flags = ?ev.flags, "request finished"
        );
        if let Some(x) = &self.exporter {
            let mut attrs = vec![
                attr("gen_ai.system", ev.provider.as_str()),
                attr("gen_ai.operation.name", "chat"),
                attr("gen_ai.request.model", ev.model.as_str()),
                attr("gen_ai.response.model", ev.upstream_model.as_str()),
                attr("gen_ai.usage.input_tokens", ev.input_tokens),
                attr("gen_ai.usage.output_tokens", ev.output_tokens),
                attr("http.response.status_code", ev.status as u64),
                attr("gateway.request_id", ev.request_id.as_str()),
                attr("gateway.key", ev.key_name.as_str()),
                attr("gateway.cache", cache),
                attr("gateway.cost_usd", ev.cost_usd),
                attr("gateway.stream", ev.stream.to_string()),
            ];
            if let Some(t) = ev.ttft {
                attrs.push(attr("gateway.ttft_ms", t.as_millis() as u64));
            }
            if let Some(e) = &ev.error_type {
                attrs.push(attr("error.type", e.as_str()));
            }
            if !ev.flags.is_empty() {
                attrs.push(attr("gateway.flags", ev.flags.join(",")));
            }
            x.emit(Span {
                trace_id: otlp::trace_id(&ev.request_id),
                span_id: otlp::root_span_id(&ev.request_id),
                parent: None,
                name: "gateway.request".into(),
                kind: 2,
                duration: ev.latency,
                attrs,
                error: ev.status >= 500 || ev.error_type.is_some(),
            });
        }
    }

    fn breaker_changed(&self, target: &str, state: BreakerState) {
        gauge!("llm_gateway_breaker_state", "target" => target.to_string()).set(state.gauge());
        tracing::warn!(target: "breaker", %target, state = state.as_str(), "circuit breaker state changed");
    }

    fn rate_limited(&self, _key: &str, kind: &'static str) {
        counter!("llm_gateway_ratelimit_rejections_total", "reason" => kind).increment(1);
    }

    fn inject_trace_headers(&self, headers: &mut HeaderMap) {
        // Without request context only a fresh, unlinked parent can be produced.
        let rid = uuid::Uuid::new_v4().to_string();
        self.inject_trace_headers_for(&rid, 0, headers);
    }

    fn inject_trace_headers_for(&self, request_id: &str, attempt: u32, headers: &mut HeaderMap) {
        if let Ok(v) = HeaderValue::from_str(&otlp::traceparent(request_id, attempt)) {
            headers.insert("traceparent", v);
        }
    }

    fn render_metrics(&self) -> Option<String> {
        self.prom.as_ref().map(|p| p.render())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::CacheStatus;
    use std::time::Duration;

    #[tokio::test]
    async fn metrics_render_and_traceparent() {
        let t = init(&ObservabilityConfig::default());
        t.request_finished(&RequestEvent {
            request_id: "r1".into(),
            key_id: "k".into(),
            key_name: "kn".into(),
            model: "fast".into(),
            provider: "mock".into(),
            upstream_model: "m".into(),
            status: 200,
            stream: false,
            latency: Duration::from_millis(210),
            ttft: None,
            input_tokens: 10,
            output_tokens: 20,
            cost_usd: 0.001,
            cache: CacheStatus::Hit,
            error_type: None,
            flags: vec!["prompt_injection".into()],
        });
        t.rate_limited("k", "rpm");
        let out = t.render_metrics().unwrap();
        for m in [
            "llm_gateway_requests_total",
            "llm_gateway_request_duration_seconds_bucket",
            "llm_gateway_tokens_total",
            "llm_gateway_cache_requests_total",
            "llm_gateway_guardrail_events_total",
            "llm_gateway_ratelimit_rejections_total",
        ] {
            assert!(out.contains(m), "missing {m}\n{out}");
        }
        let mut h = HeaderMap::new();
        t.inject_trace_headers_for("r1", 1, &mut h);
        assert!(h["traceparent"].to_str().unwrap().starts_with("00-"));
    }
}
