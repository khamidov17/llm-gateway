LLM GATEWAY: DESIGN SPEC

One line: a fast OpenAI-compatible gateway in Rust that sits between apps and LLM providers, with routing, failover, rate limits, budgets, caching, guardrails and full observability, benchmarked against LiteLLM.

1. STACK
- Rust stable (2021 edition), tokio, axum, tower/tower-http, reqwest (rustls), serde/serde_json, tracing + tracing-subscriber (JSON logs), opentelemetry + opentelemetry-otlp, metrics + metrics-exporter-prometheus, sqlx with SQLite (keys, usage ledger, request log), moka (in-memory cache), optional redis (deadpool-redis) for multi-instance rate limits and cache, figment or config for TOML + env, clap for the CLI, thiserror/anyhow.
- Single binary `llm-gateway` plus a second binary `mock-upstream` (same workspace) used by tests and benchmarks.
- Quality: cargo fmt, cargo clippy -D warnings, cargo test, cargo deny (licenses + advisories) in CI. MIT.

2. API (OpenAI compatible)
- POST /v1/chat/completions (stream and non-stream), POST /v1/embeddings, GET /v1/models. Auth: `Authorization: Bearer <virtual key>`.
- Response headers: x-gateway-request-id, x-gateway-provider, x-gateway-model, x-gateway-cache (hit|miss|semantic), x-gateway-cost-usd, x-ratelimit-* .
- Admin (admin token): POST/GET/DELETE /admin/keys (name, team, allowed models, rpm, tpm, monthly budget USD), GET /admin/usage?group_by=key|model|provider&from&to, GET /admin/requests (recent log), GET /admin/health/providers. GET /healthz, GET /metrics.
- Static admin dashboard at /dashboard (plain HTML + vanilla JS or a tiny Preact build committed as static files): usage and cost by key/model over time, latency p50/p95, cache hit rate, error rate, provider health and circuit-breaker state, recent requests (with redacted prompts).

3. PROVIDERS (translation layer, each a trait impl)
- openai and any OpenAI-compatible base URL (covers Groq, Together, vLLM, Ollama).
- anthropic: translate chat completions <-> Messages API, including system prompt, tool/function calls, and streaming SSE event translation into OpenAI chunk format with a final usage chunk.
- gemini: generateContent / streamGenerateContent translation.
- mock: the mock-upstream binary speaks OpenAI format with configurable latency, tokens/s streaming rate, error rate and 429 rate.
- Translation correctness is tested with recorded fixture files (request + raw SSE stream -> expected OpenAI chunks), so no keys are needed in CI.
- Pricing table (TOML) per model for cost accounting.

4. ROUTING AND RELIABILITY
- Config defines model aliases, e.g. `fast` -> [groq/llama, openai/gpt-mini], each target with weight, priority and timeouts.
- Strategies: priority with fallback, weighted random, lowest-latency (EWMA of time to first token), lowest-cost.
- Retries with exponential backoff + jitter on 429/5xx/timeouts/connect errors, honouring Retry-After; per-target circuit breaker (closed/open/half-open, opens on a failure rate over a rolling window with a minimum request volume, plus a panic mode that still tries the least-recently-opened target when all are open); failover to the next target. For streams, failover only before the first byte is sent to the client.
- Request timeout and first-token timeout; client disconnect cancels the upstream request.
- Connection pooling and HTTP/2 to upstreams.

5. LIMITS AND BUDGETS
- Per key: requests/min and tokens/min token buckets (in memory; Redis when REDIS_URL set, using an atomic Lua script), monthly USD budget reserved atomically before the call (exact input tokens for OpenAI-family models, a marked heuristic for others, plus the max_tokens upper bound for output) and settled after with the actual cost, refunding the difference. 429 with Retry-After when exceeded; 402-style error body when the budget is spent.
- Max tokens cap and allowed-model list per key.

6. CACHE
- Exact cache: key = hash of normalized request (model, messages, temperature, tools...), only for temperature 0 or when the client sends `x-gateway-cache: force`; TTL configurable; moka in memory or Redis. Streaming requests served from cache are replayed as a stream.
- Semantic cache (opt-in per key): embed the last user message via the configured embeddings target, cosine similarity over an HNSW index (per key + model + system prompt hash), in memory or in Redis Stack (`semantic_backend = "redis"`), threshold configurable (default 0.95). Report hit rate and a false-hit check in the eval.

7. GUARDRAILS
- PII redaction for logs and the request log (emails, phone numbers, card numbers with Luhn check, IBANs, API-key-like strings); optional `redact_upstream` per key to mask PII before it leaves.
- Prompt-injection heuristic scorer (pattern list) with mode off|flag|block per key; flagged requests are tagged in logs/metrics.
- Request body size limit.

8. OBSERVABILITY
- OpenTelemetry traces with GenAI semantic conventions (gen_ai.system, gen_ai.request.model, gen_ai.usage.input_tokens/output_tokens), one span per attempt, exported via OTLP when OTEL_EXPORTER_OTLP_ENDPOINT is set; W3C traceparent propagated to upstreams.
- Prometheus metrics: requests, errors by type, latency and TTFT histograms, tokens, cost, cache hits, breaker state, rate-limit rejections.
- docker-compose with gateway + mock-upstream + Redis + Prometheus + Grafana (provisioned dashboard JSON) + Jaeger.

9. BENCHMARK (the headline)
- Same machine, same mock-upstream (fixed 200 ms latency, streaming 50 tokens), oha (or k6) load at several concurrencies (10, 50, 200, 500).
- Compare: direct to mock (baseline), llm-gateway, LiteLLM proxy (official Docker image) configured equivalently. Report added latency p50/p99 over baseline, max sustained RPS before errors, RSS memory and CPU. Also cache-hit latency.
- Scripts in bench/, raw results committed in bench/results/, write-up in docs/benchmark.md with machine details. Be honest about setup differences.

10. TESTS
- Unit: translators, router strategies, breaker state machine, token bucket, redaction (incl. Luhn), injection scorer, cost calc.
- Integration (spawn gateway + mock-upstream on random ports): failover, retries with Retry-After, breaker open/half-open, stream passthrough and cancel, rate limit 429, budget exhaustion, cache hit/miss incl. streamed replay, admin keys API.
- Optional live smoke tests behind env keys (skipped in CI).

11. REPO LAYOUT
Cargo workspace: crates/gateway (lib + bin), crates/mock-upstream (bin); config/ (example TOML, pricing.toml); dashboard/ (static); deploy/ (compose, prometheus.yml, grafana dashboards); bench/; docs/; .github/workflows/ci.yml; Dockerfile (multi-stage, small runtime image); README.md; LICENSE.

12. README (written last)
Pitch, badges, architecture diagram (mermaid), benchmark table first, feature list, quickstart (docker compose up; curl examples incl. streaming; OpenAI SDK pointed at the gateway), config reference, dashboard screenshot, Grafana screenshot, trace screenshot, design decisions, limitations, MIT.
