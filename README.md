# rust-llm-gateway

A fast OpenAI-compatible gateway in Rust that sits between your apps and LLM providers: routing and failover, rate limits and budgets, exact and semantic caching, PII and prompt-injection guardrails, and full observability (Prometheus, OpenTelemetry traces, JSON logs, a built-in dashboard).

[![CI](https://github.com/khamidov17/rust-llm-gateway/actions/workflows/ci.yml/badge.svg)](https://github.com/khamidov17/rust-llm-gateway/actions/workflows/ci.yml) ![license MIT](https://img.shields.io/badge/license-MIT-blue)

## Benchmark

Same machine (Apple M2, 8 GB), same `mock-upstream` (fixed 200 ms latency), same load generator (`oha`, 20 s per point). Non-2xx responses were 0 in every row below; connection failures were 0 except as noted in the caveats. The gateway rows were re-run after the latest changes; the LiteLLM rows are from the earlier session. Full tables, setup differences and caveats: [docs/benchmark.md](docs/benchmark.md).

**Non-streaming chat completions, 200 ms upstream**

| Concurrency | Direct p50 | llm-gateway p50 (added) | LiteLLM p50 (added) | llm-gateway p99 (added) | LiteLLM p99 (added) | RPS direct / gateway / LiteLLM |
|---|---|---|---|---|---|---|
| 10 | 202.8 ms | 203.7 ms (+0.9) | 300.1 ms (+97.7) | 215.7 ms (-5.8, noise) | 4395.8 ms (+4190) | 49 / 49 / 26 |
| 50 | 203.6 ms | 204.4 ms (+0.7) | 717.8 ms (+514.9) | 222.2 ms (+14.8) | 1073.5 ms (+863) | 247 / 245 / 73 |
| 200 | 203.0 ms | 203.3 ms (+0.3) | 1313.1 ms (+1109.9) | 220.6 ms (+11.1) | 5199.4 ms (+4988) | 990 / 979 / 146 |
| 500 | 202.8 ms | 203.1 ms (+0.3) | 1795.9 ms (+1592.3) | 273.4 ms (+59.5) | 17149.6 ms (+16933) | 2474 / 2449 / 155 |

**Throughput ceiling (0 ms upstream, c=50) and resources**

| | Direct (mock) | llm-gateway | LiteLLM (1 worker) |
|---|---|---|---|
| Requests/s | 127,182 | 19,795 | 89 |
| p50 / p99 | 0.4 / 0.9 ms | 2.1 / 9.3 ms | 443.6 / 4987.8 ms |
| Peak RSS (200 ms runs) | 16-29 MB | 16-68 MB | about 1.17 GB |

Exact cache hit (temperature 0): 0.2 ms p50 at c=10, 4.8 ms at c=200, 35-40k requests/s.

Honest caveats: single run per point on a laptop; LiteLLM ran in Docker Desktop with its default single worker and no database, while the gateway used all cores and wrote every request to SQLite; a few dozen connection resets appeared in two high-concurrency points (loaded laptop); a 4-worker LiteLLM attempt was unstable and is reported but not trusted. LiteLLM can very likely be tuned well beyond this. The mock is cheap, so this measures proxy overhead only. Reproduce with `bench/all.sh`.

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
* Routing: model aliases with priority/fallback, weighted random, lowest latency (EWMA of time to first token), lowest cost; retries with backoff and jitter honouring `Retry-After`; per-target circuit breaker (rolling failure-rate window with a minimum request count, plus a panic mode that still tries the longest-open target when every target is open); failover before the first streamed byte; client disconnect cancels the upstream request.
* Limits: per-key requests/min and tokens/min (in memory, or Redis with an atomic Lua script), monthly USD budget (reserved before the call from an exact tiktoken count of the input for OpenAI-family models, a marked chars/4 heuristic otherwise, plus the output upper bound `max_tokens`; settled to the actual cost after), max-tokens cap, allowed-model list.
* Cache: exact cache (moka, optional Redis) for temperature 0 or `x-gateway-cache: force`, streamed replay; opt-in semantic cache (embedding of the last user message, cosine similarity, threshold 0.95, scoped by key, model and system prompt) with an in-memory HNSW index per bucket or, with `semantic_backend = "redis"`, a shared RediSearch vector index (Redis Stack). `x-gateway-cache: bypass` skips it.
* Guardrails: PII redaction for logs (emails, phones, cards with Luhn, IBANs with mod 97, API-key-like strings), optional `redact_upstream` per key, prompt-injection scorer with `off|flag|block` per key, body size limit.
* Observability: Prometheus metrics, OpenTelemetry traces with GenAI attributes and `traceparent` propagation, JSON logs, a static dashboard at `/dashboard`.
* Nightly live smoke tests against Groq, OpenAI and Anthropic (`.github/workflows/live.yml`, skipped unless you add the API keys as repository secrets).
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
| `[routing]` / `[routing.breaker]` | `max_attempts_per_target`, `base_backoff_ms`, `max_backoff_ms`, `max_retry_after_ms`, `request_timeout_ms`, `first_token_timeout_ms`, `ewma_alpha`; breaker: `failure_rate_threshold`, `min_requests`, `window_ms`, `open_ms`, `half_open_probes`, `panic_mode` (the old `failure_threshold` key is rejected) |
| `[providers.NAME]` | `kind` (openai, anthropic, gemini), `base_url`, `api_key` |
| `[models.ALIAS]` | `strategy`, `[[models.ALIAS.targets]]` with `provider`, `model`, `weight`, `priority`, `timeout_ms` |
| `[cache]` | `enabled`, `ttl_secs`, `max_entries`, `semantic_backend` (`memory` or `redis`), `[cache.semantic]` with `embedding_model`, `threshold`, `max_entries_per_bucket` |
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

* Breaker panic mode can send traffic to a target that is really down; that is the price of never returning 503 solely because every breaker is open.
* The semantic cache is approximate (HNSW). Index build is slow (about 2.8 ms per insert at 100k entries) and at the default bucket size (1000 entries) it is not faster than a linear scan: in a single run on a loaded laptop, 1k entries took 0.49 ms p50 with HNSW versus 0.26 ms linear, while 100k entries took 8.5 ms versus 26.9 ms (p99 was not better). The gain only shows with large buckets; see `bench/results/semantic-lookup.md`.
* The Redis semantic backend needs Redis Stack (RediSearch) and supports a single node or Sentinel, not Redis Cluster. When Redis is unreachable lookups degrade to cache misses.
* Output tokens cannot be known before the call: the budget reserves `max_tokens` (an upper bound), or `server.default_max_output_tokens`, which is only an estimate when the client sets no `max_tokens`; actual cost is charged afterwards, so real spend can exceed the reservation.
* The exact input token count covers OpenAI-family models; other models use a chars/4 heuristic, and tool calls and images are approximate.
* The live tests and the nightly workflow have never been run against a real provider or on GitHub (they need your API keys as repository secrets); the default Anthropic model name may need updating through the `*_LIVE_MODEL` variables.
* The benchmark is single-run per point on one laptop, and LiteLLM is measured in one configuration.

## License

MIT, see [LICENSE](LICENSE).
