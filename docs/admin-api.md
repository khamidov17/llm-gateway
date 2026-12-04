# Admin API

All `/admin/*` endpoints need `Authorization: Bearer <admin token>` (`server.admin_token`,
usually `env:GATEWAY_ADMIN_TOKEN`). Errors use the OpenAI error body
`{"error": {"message", "type", "code", "param"}}`.

## POST /admin/keys

Body (only `name` is required):

```json
{"name": "team-search", "team": "search", "allowed_models": ["fast"], "rpm": 60, "tpm": 100000,
 "monthly_budget_usd": 25.0, "max_tokens": 2048, "semantic_cache": false,
 "redact_upstream": false, "injection_mode": "off"}
```

`injection_mode` is `off`, `flag` or `block`. Empty `allowed_models` allows every model.
Returns `201` with the key object plus the plaintext secret in `key` (shown once):

```json
{"id": "uuid", "name": "...", "team": null, "allowed_models": [], "rpm": 60, "tpm": null,
 "monthly_budget_usd": 25.0, "max_tokens": null, "semantic_cache": false, "redact_upstream": false,
 "injection_mode": "off", "created_at": 1700000000000, "spent_this_month_usd": 0.0, "key": "sk-gw-..."}
```

## GET /admin/keys

`{"data": [<key object without "key">, ...]}`; `spent_this_month_usd` is live.

## DELETE /admin/keys/{id}

Revokes the key: `{"id": "...", "deleted": true}`; `404` if unknown or already revoked.

## GET /admin/usage

Query: `group_by` = `key` (default) | `model` | `provider` | `time`; `from`, `to` as unix
seconds, unix milliseconds or RFC 3339; for `time`, optional `bucket` in seconds (default: range / 24).

```json
{"group_by": "model", "from": 1700000000000, "to": null,
 "rows": [{"name": "fast", "requests": 10, "errors": 1, "cache_hits": 3, "input_tokens": 900,
           "output_tokens": 410, "cost_usd": 0.0123, "p50_ms": 240.0, "p95_ms": 610.0}]}
```

For `group_by=time` each row also has `bucket` (`HH:MM` UTC label) and `bucket_start_ms`.
`errors` counts HTTP status >= 400; `cache_hits` counts exact and semantic hits.

## GET /admin/requests

Query: `limit` (default 50, max 500), `key_id`. Newest first. `prompt` is the last user message,
clipped to 300 characters and passed through the guardrail redactor.

```json
{"rows": [{"id": "req_...", "ts": 1700000000000, "key": "team-search", "key_id": "uuid", "model": "fast",
           "provider": "groq", "upstream_model": "llama-3.1-8b-instant", "status": 200, "stream": false,
           "latency_ms": 180, "ttft_ms": 180, "input_tokens": 12, "output_tokens": 30, "cost_usd": 0.00001,
           "cache": "miss", "error_type": null, "flags": "", "prompt": "..."}]}
```

Status `499` means the client disconnected mid-stream; `502` an upstream failure mid-stream.

## GET /admin/health/providers

```json
{"providers": [{"name": "groq", "breaker": "closed", "ewma_ttft_ms": 120.5, "error_rate": 0.004}],
 "targets": [{"id": "groq/llama-3.1-8b-instant", "provider": "groq", "model": "llama-3.1-8b-instant",
              "breaker": "closed", "ewma_ttft_ms": 120.5}]}
```

`breaker` is `closed`, `open` or `half_open` (worst target per provider); `error_rate` covers the last 15 minutes.

## Client endpoints

`POST /v1/chat/completions`, `POST /v1/embeddings`, `GET /v1/models`, `GET /healthz`, `GET /metrics`,
static dashboard at `/dashboard/`. Response headers: `x-gateway-request-id`, `x-gateway-provider`,
`x-gateway-model` (upstream model used), `x-gateway-cache` (`hit`, `miss`, `semantic`),
`x-gateway-cost-usd` (non-streaming only: cost is unknown when streaming headers are sent), and
`x-ratelimit-{limit,remaining}-{requests,tokens}` for keys with limits.
