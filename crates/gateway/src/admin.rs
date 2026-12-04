//! Admin API: keys, usage, request log and provider health. See docs/admin-api.md.

use crate::auth::{bearer, ct_eq};
use crate::error::GatewayError;
use crate::keys::{InjectionMode, VirtualKey};
use crate::state::AppState;
use crate::store::{UsageGroup, UsageQuery};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

type St = State<Arc<AppState>>;

fn require_admin(st: &AppState, headers: &HeaderMap) -> Result<(), GatewayError> {
    let expected = st
        .admin_token
        .as_deref()
        .ok_or_else(|| GatewayError::Forbidden("admin API is disabled".into()))?;
    match bearer(headers) {
        Some(t) if ct_eq(t.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(GatewayError::Unauthorized),
    }
}

fn key_json(k: &VirtualKey, spent: Option<f64>) -> Value {
    json!({
        "id": k.id,
        "name": k.name,
        "team": k.team,
        "allowed_models": k.allowed_models,
        "rpm": k.rpm,
        "tpm": k.tpm,
        "monthly_budget_usd": k.monthly_budget_usd,
        "max_tokens": k.max_tokens,
        "semantic_cache": k.semantic_cache,
        "redact_upstream": k.redact_upstream,
        "injection_mode": k.injection_mode.as_str(),
        "created_at": k.created_at,
        "spent_this_month_usd": spent,
    })
}

#[derive(Deserialize)]
pub struct NewKeyBody {
    name: String,
    team: Option<String>,
    #[serde(default)]
    allowed_models: Vec<String>,
    rpm: Option<u64>,
    tpm: Option<u64>,
    monthly_budget_usd: Option<f64>,
    max_tokens: Option<u64>,
    #[serde(default)]
    semantic_cache: bool,
    #[serde(default)]
    redact_upstream: bool,
    injection_mode: Option<String>,
}

pub async fn create_key(
    State(st): St,
    headers: HeaderMap,
    Json(b): Json<NewKeyBody>,
) -> Result<Response, GatewayError> {
    require_admin(&st, &headers)?;
    if b.name.trim().is_empty() {
        return Err(GatewayError::BadRequest("`name` is required".into()));
    }
    if b.monthly_budget_usd
        .is_some_and(|v| v < 0.0 || !v.is_finite())
    {
        return Err(GatewayError::BadRequest(
            "`monthly_budget_usd` must be a non-negative number".into(),
        ));
    }
    let key = VirtualKey {
        id: String::new(),
        name: b.name,
        team: b.team,
        allowed_models: b.allowed_models,
        rpm: b.rpm,
        tpm: b.tpm,
        monthly_budget_usd: b.monthly_budget_usd,
        max_tokens: b.max_tokens,
        semantic_cache: b.semantic_cache,
        redact_upstream: b.redact_upstream,
        injection_mode: InjectionMode::parse(b.injection_mode.as_deref().unwrap_or("off")),
        created_at: Utc::now().timestamp_millis(),
    };
    let (k, secret) = st.keys.create(key).await?;
    let mut v = key_json(&k, Some(0.0));
    v["key"] = json!(secret);
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

pub async fn list_keys(State(st): St, headers: HeaderMap) -> Result<Json<Value>, GatewayError> {
    require_admin(&st, &headers)?;
    let now = Utc::now().timestamp_millis();
    let mut out = Vec::new();
    for k in st.keys.list() {
        let spent = st.budgets.spent(&k.id, now).await;
        out.push(key_json(&k, Some(spent)));
    }
    Ok(Json(json!({"data": out})))
}

pub async fn delete_key(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, GatewayError> {
    require_admin(&st, &headers)?;
    if st.keys.revoke(&id, Utc::now().timestamp_millis()).await? {
        Ok(Json(json!({"id": id, "deleted": true})).into_response())
    } else {
        Err(GatewayError::NotFound(format!("key `{id}` not found")))
    }
}

/// Parse unix seconds, unix milliseconds or RFC 3339 into milliseconds.
fn parse_time(s: &str) -> Option<i64> {
    if let Ok(n) = s.parse::<i64>() {
        return Some(if n.abs() < 100_000_000_000 {
            n * 1000
        } else {
            n
        });
    }
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

fn group_json(g: &UsageGroup) -> Value {
    json!({
        "name": g.key,
        "requests": g.requests,
        "errors": g.errors,
        "cache_hits": g.cache_hits,
        "input_tokens": g.input_tokens,
        "output_tokens": g.output_tokens,
        "cost_usd": g.cost_usd,
        "p50_ms": g.latency_p50_ms,
        "p95_ms": g.latency_p95_ms,
    })
}

pub async fn usage(
    State(st): St,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, GatewayError> {
    require_admin(&st, &headers)?;
    let group_by = q.get("group_by").map(String::as_str).unwrap_or("key");
    let now = Utc::now().timestamp_millis();
    let to = q.get("to").and_then(|s| parse_time(s));
    let from = q.get("from").and_then(|s| parse_time(s));
    let uq = UsageQuery {
        from_ms: from,
        to_ms: to,
    };
    let rows: Vec<Value> = match group_by {
        "key" | "model" | "provider" => st
            .store
            .usage(group_by, &uq)
            .await?
            .iter()
            .map(group_json)
            .collect(),
        "time" => {
            let span = to.unwrap_or(now) - from.unwrap_or(now - 24 * 3_600_000);
            let bucket_ms = q
                .get("bucket")
                .and_then(|b| b.parse::<i64>().ok())
                .map(|s| s * 1000)
                .unwrap_or((span / 24).max(60_000));
            st.store
                .usage_series(bucket_ms, &uq)
                .await?
                .iter()
                .map(|g| {
                    let start: i64 = g.key.parse().unwrap_or(0);
                    let label = Utc
                        .timestamp_millis_opt(start)
                        .single()
                        .map(|d| d.format("%H:%M").to_string())
                        .unwrap_or_default();
                    let mut v = group_json(g);
                    v["bucket"] = json!(label);
                    v["bucket_start_ms"] = json!(start);
                    v
                })
                .collect()
        }
        other => {
            return Err(GatewayError::BadRequest(format!(
                "unknown group_by `{other}` (use key, model, provider or time)"
            )))
        }
    };
    Ok(Json(
        json!({"group_by": group_by, "from": from, "to": to, "rows": rows}),
    ))
}

pub async fn requests(
    State(st): St,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, GatewayError> {
    require_admin(&st, &headers)?;
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 500);
    let recs = st
        .store
        .recent_requests(limit, q.get("key_id").map(String::as_str))
        .await?;
    let rows: Vec<Value> = recs
        .iter()
        .map(|r| {
            json!({
                "id": r.id, "ts": r.ts, "key": r.key_name, "key_id": r.key_id, "model": r.model,
                "provider": r.provider, "upstream_model": r.upstream_model, "status": r.status,
                "stream": r.stream, "latency_ms": r.latency_ms, "ttft_ms": r.ttft_ms,
                "input_tokens": r.input_tokens, "output_tokens": r.output_tokens, "cost_usd": r.cost_usd,
                "cache": r.cache, "error_type": r.error_type, "flags": r.flags, "prompt": r.prompt_preview,
            })
        })
        .collect();
    Ok(Json(json!({"rows": rows})))
}

fn worst(a: &str, b: &str) -> String {
    let rank = |s: &str| match s {
        "open" => 2,
        "half_open" => 1,
        _ => 0,
    };
    if rank(b) > rank(a) { b } else { a }.to_string()
}

pub async fn provider_health(
    State(st): St,
    headers: HeaderMap,
) -> Result<Json<Value>, GatewayError> {
    require_admin(&st, &headers)?;
    let now = Instant::now();
    let since = Utc::now().timestamp_millis() - 15 * 60_000;
    let recent: HashMap<String, UsageGroup> = st
        .store
        .usage(
            "provider",
            &UsageQuery {
                from_ms: Some(since),
                to_ms: None,
            },
        )
        .await?
        .into_iter()
        .map(|g| (g.key.clone(), g))
        .collect();
    let mut targets = Vec::new();
    let mut by_provider: HashMap<String, (String, Vec<f64>)> = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for r in st.router.routes() {
        for t in &r.targets {
            if !seen.insert(t.id.clone()) {
                continue;
            }
            let state = t.breaker.state(now).as_str();
            targets.push(json!({
                "id": t.id, "provider": t.provider_name, "model": t.upstream_model,
                "breaker": state, "ewma_ttft_ms": t.ewma_ttft_ms(),
            }));
            let e = by_provider
                .entry(t.provider_name.clone())
                .or_insert_with(|| ("closed".into(), vec![]));
            e.0 = worst(&e.0, state);
            if let Some(l) = t.ewma_ttft_ms() {
                e.1.push(l);
            }
        }
    }
    let mut providers: Vec<Value> = by_provider
        .into_iter()
        .map(|(name, (breaker, lat))| {
            let rate = recent
                .get(&name)
                .map(|g| g.errors as f64 / g.requests.max(1) as f64)
                .unwrap_or(0.0);
            let ewma = if lat.is_empty() {
                0.0
            } else {
                lat.iter().sum::<f64>() / lat.len() as f64
            };
            json!({"name": name, "breaker": breaker, "ewma_ttft_ms": ewma, "error_rate": rate})
        })
        .collect();
    providers.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(Json(json!({"providers": providers, "targets": targets})))
}
