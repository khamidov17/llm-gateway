//! Upstream execution: retries with backoff, Retry-After, circuit breaking and
//! failover across targets. Streams fail over only before the first chunk.

use crate::breaker::Permit;
use crate::config::RoutingConfig;
use crate::error::GatewayError;
use crate::pipeline::{AttemptEvent, BreakerState, Telemetry};
use crate::providers::{Call, ChunkStream, ErrorKind, UpstreamBody, UpstreamError};
use crate::router::{Route, Target};
use crate::types::ChatRequest;
use axum::http::HeaderMap;
use futures::StreamExt;
use rand::Rng;
use serde_json::Value;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::Instrument;

pub struct Executed<T> {
    pub value: T,
    pub target: Arc<Target>,
    pub attempts: u32,
    /// Time from the start of the winning attempt until the result (first chunk for streams).
    pub ttft: Duration,
}

/// Exponential backoff with full jitter: random in `[0, min(max, base * 2^attempt)]`,
/// but never below half of the exponential step so retries still spread out.
pub fn backoff(cfg: &RoutingConfig, attempt: u32, rng: &mut impl Rng) -> Duration {
    let exp = cfg
        .base_backoff_ms
        .saturating_mul(1u64 << attempt.min(16))
        .min(cfg.max_backoff_ms);
    let ms = rng.gen_range(exp / 2..=exp.max(1));
    Duration::from_millis(ms)
}

fn notify(tel: &dyn Telemetry, t: &Target, st: Option<BreakerState>) {
    if let Some(s) = st {
        tel.breaker_changed(&t.id, s);
    }
}

/// Generic retry / failover loop. `f` performs a single attempt on a target.
pub async fn run<T, F, Fut>(
    cfg: &RoutingConfig,
    tel: &dyn Telemetry,
    request_id: &str,
    route: &Route,
    f: F,
) -> Result<Executed<T>, GatewayError>
where
    F: Fn(Arc<Target>, HeaderMap) -> Fut,
    Fut: Future<Output = Result<T, UpstreamError>>,
{
    let mut order = route.ordered(&mut rand::thread_rng());
    // Panic mode: every target is blocked, so rather than failing the whole
    // alias try the target that has been open the longest (most likely to have
    // recovered). Requests for it bypass the breaker.
    let mut panic = false;
    if cfg.breaker.panic_mode && !order.is_empty() {
        let now = Instant::now();
        if order.iter().all(|t| t.breaker.is_blocking(now)) {
            if let Some(t) = order.iter().min_by_key(|t| t.breaker.opened_at()).cloned() {
                tracing::warn!(alias = %route.alias, target = %t.id, "all targets unavailable; panic mode");
                order = vec![t];
                panic = true;
            }
        }
    }
    let mut last_err: Option<UpstreamError> = None;
    let mut attempts = 0u32;
    for target in order {
        for try_n in 0..cfg.max_attempts_per_target.max(1) {
            let (mut permit, changed) = target.breaker.acquire(Instant::now());
            notify(tel, &target, changed);
            if panic && permit == Permit::Denied {
                permit = Permit::Panic;
            }
            if permit == Permit::Denied {
                break;
            }
            attempts += 1;
            let mut headers = HeaderMap::new();
            tel.inject_trace_headers_for(request_id, attempts, &mut headers);
            let start = Instant::now();
            let res = f(target.clone(), headers).await;
            let dur = start.elapsed();
            let mut ev = AttemptEvent {
                request_id: request_id.to_string(),
                provider: target.provider_name.clone(),
                model: target.upstream_model.clone(),
                attempt: attempts,
                duration: dur,
                status: None,
                error_kind: None,
            };
            match res {
                Ok(value) => {
                    ev.status = Some(200);
                    tel.attempt_finished(&ev);
                    notify(
                        tel,
                        &target,
                        target.breaker.on_success(permit, Instant::now()),
                    );
                    target.record_latency(dur, cfg.ewma_alpha);
                    return Ok(Executed {
                        value,
                        target,
                        attempts,
                        ttft: dur,
                    });
                }
                Err(e) => {
                    ev.status = e.status;
                    ev.error_kind = Some(e.label());
                    tel.attempt_finished(&ev);
                    if e.counts_against_breaker() {
                        notify(
                            tel,
                            &target,
                            target.breaker.on_failure(permit, Instant::now()),
                        );
                    } else {
                        target.breaker.release(permit);
                    }
                    tracing::warn!(target = %target.id, attempt = attempts, error = %e, kind = e.label(), "upstream attempt failed");
                    if !e.retryable() {
                        return Err(e.into_gateway());
                    }
                    let retry_after = e.retry_after;
                    last_err = Some(e);
                    if try_n + 1 >= cfg.max_attempts_per_target.max(1) {
                        break;
                    }
                    let mut wait = backoff(cfg, try_n, &mut rand::thread_rng());
                    if let Some(ra) = retry_after {
                        if ra > Duration::from_millis(cfg.max_retry_after_ms) {
                            break; // too long to wait: fail over instead
                        }
                        wait = wait.max(ra);
                    }
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }
    Err(match last_err {
        Some(e) => e.into_gateway(),
        None => GatewayError::NoTargetAvailable,
    })
}

fn elapsed_err() -> UpstreamError {
    UpstreamError::new(ErrorKind::Timeout, "upstream timed out")
}

/// One chat attempt: enforces timeouts and, for streams, waits for the first chunk.
async fn chat_attempt(
    target: Arc<Target>,
    req: &ChatRequest,
    headers: HeaderMap,
) -> Result<UpstreamBody, UpstreamError> {
    let call = Call {
        model: &target.upstream_model,
        req,
        headers,
    };
    if !req.stream {
        return tokio::time::timeout(target.timeout, target.provider.chat(&call))
            .await
            .map_err(|_| elapsed_err())?;
    }
    let first = async {
        match target.provider.chat(&call).await? {
            UpstreamBody::Complete(v) => Ok(UpstreamBody::Complete(v)),
            UpstreamBody::Stream(mut s) => match s.next().await {
                None => Err(UpstreamError::new(
                    ErrorKind::Protocol,
                    "upstream closed the stream before any data",
                )),
                Some(Err(e)) => Err(e),
                Some(Ok(first)) => {
                    let rest: ChunkStream =
                        Box::pin(futures::stream::once(async { Ok(first) }).chain(s));
                    Ok(UpstreamBody::Stream(rest))
                }
            },
        }
    };
    tokio::time::timeout(target.first_token_timeout, first)
        .await
        .map_err(|_| elapsed_err())?
}

pub async fn execute_chat(
    cfg: &RoutingConfig,
    tel: &dyn Telemetry,
    request_id: &str,
    route: &Route,
    req: &ChatRequest,
) -> Result<Executed<UpstreamBody>, GatewayError> {
    run(cfg, tel, request_id, route, |target, headers| {
        let span = tracing::info_span!(
            "gen_ai.chat",
            "gen_ai.operation.name" = "chat",
            "gen_ai.system" = %target.provider_name,
            "gen_ai.request.model" = %target.upstream_model,
            "gen_ai.usage.input_tokens" = tracing::field::Empty,
            "gen_ai.usage.output_tokens" = tracing::field::Empty,
        );
        let s2 = span.clone();
        async move {
            let r = chat_attempt(target, req, headers).await;
            if let Ok(UpstreamBody::Complete(v)) = &r {
                if let Some(u) = crate::types::Usage::from_value(v) {
                    s2.record("gen_ai.usage.input_tokens", u.prompt_tokens);
                    s2.record("gen_ai.usage.output_tokens", u.completion_tokens);
                }
            }
            r
        }
        .instrument(span)
    })
    .await
}

pub async fn execute_embeddings(
    cfg: &RoutingConfig,
    tel: &dyn Telemetry,
    request_id: &str,
    route: &Route,
    body: &Value,
) -> Result<Executed<Value>, GatewayError> {
    run(cfg, tel, request_id, route, |target, headers| async move {
        tokio::time::timeout(
            target.timeout,
            target
                .provider
                .embeddings(&target.upstream_model, body, headers),
        )
        .await
        .map_err(|_| elapsed_err())?
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    #[test]
    fn backoff_grows_and_caps() {
        let cfg = RoutingConfig {
            base_backoff_ms: 100,
            max_backoff_ms: 1000,
            ..Default::default()
        };
        let mut rng = StdRng::seed_from_u64(7);
        for _ in 0..50 {
            let a0 = backoff(&cfg, 0, &mut rng).as_millis();
            assert!((50..=100).contains(&a0));
            let a5 = backoff(&cfg, 5, &mut rng).as_millis();
            assert!((500..=1000).contains(&a5));
        }
    }
}
