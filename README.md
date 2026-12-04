# llm-gateway

A fast OpenAI-compatible gateway in Rust that sits between your apps and LLM providers: routing and failover, rate limits and budgets, exact and semantic caching, PII and prompt-injection guardrails, and full observability (Prometheus, OpenTelemetry traces, JSON logs, a built-in dashboard).

[![CI](https://github.com/khamidov17/llm-gateway/actions/workflows/ci.yml/badge.svg)](https://github.com/khamidov17/llm-gateway/actions/workflows/ci.yml) ![license MIT](https://img.shields.io/badge/license-MIT-blue)

## Benchmark

Same machine (Apple M2, 8 GB), same `mock-upstream` (fixed 200 ms latency), same load generator (`oha`, 20 s per point). Non-2xx / connection failures were 0 in every row below. Full tables, setup differences and caveats: [docs/benchmark.md](docs/benchmark.md).

**Non-streaming chat completions, 200 ms upstream**

| Concurrency | Direct p50 | llm-gateway p50 (added) | LiteLLM p50 (added) | llm-gateway p99 (added) | LiteLLM p99 (added) | RPS direct / gateway / LiteLLM |
|---|---|---|---|---|---|---|
| 10 | 202.4 ms | 204.5 ms (+2.1) | 300.1 ms (+97.7) | 206.6 ms (+0.8) | 4395.8 ms (+4190) | 49 / 49 / 26 |
| 50 | 202.9 ms | 204.8 ms (+1.9) | 717.8 ms (+514.9) | 209.5 ms (-1.0) | 1073.5 ms (+863) | 247 / 245 / 73 |
| 200 | 203.2 ms | 204.4 ms (+1.2) | 1313.1 ms (+1109.9) | 221.5 ms (+9.9) | 5199.4 ms (+4988) | 990 / 980 / 146 |
| 500 | 203.6 ms | 203.2 ms (-0.4, noise) | 1795.9 ms (+1592.3) | 241.0 ms (+23.9) | 17149.6 ms (+16933) | 2449 / 2450 / 155 |

**Throughput ceiling (0 ms upstream, c=50) and resources**

| | Direct (mock) | llm-gateway | LiteLLM (1 worker) |
|---|---|---|---|
| Requests/s | 123,351 | 26,008 | 89 |
| p50 / p99 | 0.4 / 1.1 ms | 1.8 / 4.4 ms | 443.6 / 4987.8 ms |
| Peak RSS (200 ms runs) | 6-29 MB | 20-67 MB | about 1.17 GB |

Exact cache hit (temperature 0): 0.2 ms p50 at c=10, 4.1 ms at c=200, 32-43k requests/s.

Honest caveats: single run per point on a laptop; LiteLLM ran in Docker Desktop with its default single worker and no database, while the gateway used all cores and wrote every request to SQLite; a 4-worker LiteLLM attempt was unstable and is reported but not trusted. LiteLLM can very likely be tuned well beyond this. The mock is cheap, so this measures proxy overhead only. Reproduce with `bench/all.sh`.

## Architecture

```mermaid
flowchart LR
  C[Client / OpenAI SDK] -->|Bearer virtual key| G
  subgraph G[llm-gateway]
    A[Auth + limits + budget] --> GR[Guardrails: PII, injection]
    GR --> CA[Cache: exact, semantic]
    CA --> R[Router: priority / weighted / latency / cost]
    R --> BR[Retries + circuit breaker]
  end
  BR --> P1[OpenAI-compatible]
  BR --> P2[Anthropic]
  BR --> P3[Gemini]
  G --> S[(SQLite ledger)]
  G --> RD[(Redis: shared limits + cache)]
  G -->|/metrics| PR[Prometheus -> Grafana]
  G -->|OTLP| J[Jaeger]
```

## Features

* OpenAI-compatible `POST /v1/chat/completions` (stream and non-stream), `/v1/embeddings`, `/v1/models`; response headers `x-gateway-request-id|provider|model|cache|cost-usd` and `x-ratelimit-*`.
* Providers: any OpenAI-compatible base URL (OpenAI, Groq, Together, vLLM, Ollama), Anthropic Messages and Gemini translation including tool calls and SSE streaming, tested with recorded fixtures.
* Routing: model aliases with priority/fallback, weighted random, lowest latency (EWMA of time to first token), lowest cost; retries with backoff and jitter honouring `Retry-After`; per-target circuit breaker; failover before the first streamed byte; client disconnect cancels the upstream request.
* Limits: per-key requests/min and tokens/min (in memory, or Redis with an atomic Lua script), monthly USD budget (estimate before, actual after), max-tokens cap, allowed-model list.
* Cache: exact cache (moka, optional Redis) for temperature 0 or `x-gateway-cache: force`, streamed replay; opt-in semantic cache (embedding of the last user message, cosine similarity, threshold 0.95, scoped by key, model and system prompt). `x-gateway-cache: bypass` skips it.
* Guardrails: PII redaction for logs (emails, phones, cards with Luhn, IBANs with mod 97, API-key-like strings), optional `redact_upstream` per key, prompt-injection scorer with `off|flag|block` per key, body size limit.
* Observability: Prometheus metrics, OpenTelemetry traces with GenAI attributes and `traceparent` propagation, JSON logs, a static dashboard at `/dashboard`.
* Admin API for keys, usage, request log and provider health: [docs/admin-api.md](docs/admin-api.md).

## Quickstart

```bash
docker compose -f deploy/docker-compose.yml up -d --build
# gateway :8080, Grafana :3000, Prometheus :9090, Jaeger :16686

# create a virtual key (admin token from the compose file)
KEY=$(curl -s -X POST localhost:8080/admin/keys \
  -H 'Authorization: Bearer admin-dev-token' -H 'content-type: application/json' \
  -d '{"name":"demo","rpm":60,"semantic_cache":true,"injection_mode":"flag"}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["key"])')

curl -s localhost:8080/v1/chat/completions -H "Authorization: Bearer $KEY" -H 'content-type: application/json' \
  -d '{"model":"fast","temperature":0,"messages":[{"role":"user","content":"Hello"}]}'

# streaming
curl -N localhost:8080/v1/chat/completions -H "Authorization: Bearer $KEY" -H 'content-type: application/json' \
  -d '{"model":"fast","stream":true,"messages":[{"role":"user","content":"Hello"}]}'
```

The compose stack points the gateway at the bundled mock upstream; edit `deploy/gateway.compose.toml` to use real providers. Open `http://localhost:8080/dashboard/` and paste the admin token.

OpenAI SDK:

```python
from openai import OpenAI
client = OpenAI(base_url="http://localhost:8080/v1", api_key=KEY)
print(client.chat.completions.create(model="fast", messages=[{"role": "user", "content": "Hi"}]))
```

Without Docker: `cargo run --release --bin llm-gateway -- --config config/gateway.example.toml` (set `GATEWAY_ADMIN_TOKEN` and the provider API keys).

## Configuration

TOML, secrets as `env:NAME`. See [config/gateway.example.toml](config/gateway.example.toml) and [config/pricing.toml](config/pricing.toml).

| Section | Keys |
|---|---|
| `[server]` | `listen`, `admin_token`, `database_url`, `max_body_bytes`, `dashboard_dir`, `pricing_file`, `redis_url` (or `REDIS_URL`) |
| `[routing]` / `[routing.breaker]` | `max_attempts_per_target`, `base_backoff_ms`, `max_backoff_ms`, `max_retry_after_ms`, `request_timeout_ms`, `first_token_timeout_ms`, `ewma_alpha`; `failure_threshold`, `open_ms`, `half_open_probes` |
| `[providers.NAME]` | `kind` (openai, anthropic, gemini), `base_url`, `api_key` |
| `[models.ALIAS]` | `strategy`, `[[models.ALIAS.targets]]` with `provider`, `model`, `weight`, `priority`, `timeout_ms` |
| `[cache]` | `enabled`, `ttl_secs`, `max_entries`, `[cache.semantic]` with `embedding_model`, `threshold`, `max_entries_per_bucket` |
| `[guardrails]` | `enabled`, `injection_threshold` |
| `[observability]` | `json_logs`, `metrics`, `service_name`, `otlp_endpoint` (or `OTEL_EXPORTER_OTLP_ENDPOINT`, OTLP/HTTP) |

## Screenshots

Dashboard (live, from the compose stack):

![dashboard](docs/img/dashboard.png)

Grafana (provisioned dashboard):

![grafana](docs/img/grafana.png)

Trace in Jaeger (request span with an upstream attempt span):

![trace](docs/img/jaeger-trace.png)

## Design decisions

* One binary, SQLite for keys, ledger and request log; Redis only when you run several instances.
* Messages are kept as raw JSON so provider-specific fields survive the proxy.
* Cache, guardrails and telemetry are traits behind small hook points in the request pipeline, so each is testable on its own.
* Traces are exported by a small built-in OTLP/HTTP JSON exporter instead of the opentelemetry crates; trace and span ids derive from the request id, so the `traceparent` sent upstream matches the exported spans without shared state. Trade-off: no incoming `traceparent` is joined yet and only OTLP/HTTP (port 4318) is supported.
* Cache entries are scoped per virtual key to avoid cross-tenant leaks, at the cost of hit rate.

## Limitations

* Circuit breaker counts consecutive failures; with a single target a burst of connect errors can open it (the benchmark hit this; see docs/benchmark.md).
* Semantic cache is an in-memory linear scan per bucket, fine for thousands of entries, not millions; it is not shared across instances.
* Token counts for budgeting before the call are estimates.
* Live tests against real providers are not run in CI.
* The benchmark compares against LiteLLM in one configuration on one laptop.

## License

MIT, see [LICENSE](LICENSE).
