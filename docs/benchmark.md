# Benchmark: direct vs llm-gateway vs LiteLLM

Same machine, same `mock-upstream`, same load generator. Raw `oha` JSON and resource samples are in `bench/results/`; `bench/summarize.py` regenerates the tables below; `bench/run.sh` and `bench/all.sh` reproduce them.

## Setup

| | |
|---|---|
| Machine | Apple M2, 8 cores, 8 GB RAM, macOS 27.0 (a laptop, not a quiet server) |
| Load generator | oha 1.17.0, 20 s per point after a stepped warm-up (c=20, 100, 250, 500; 3 s each) |
| Upstream | `mock-upstream` release build, fixed 200 ms latency (and 0 ms for the throughput-ceiling runs); streaming mode sends 50 tokens |
| llm-gateway | `cargo build --release`, run natively, SQLite request log on, JSON request logs on, one virtual key, default routing |
| LiteLLM | `ghcr.io/berriai/litellm:main-stable` (litellm 1.112.1, digest sha256:2a7674629d36...), Docker Desktop, 1 worker (its default), no database, config in `bench/litellm.yaml`, pointed at the mock through `host.docker.internal` |
| Direct | oha straight to the mock |

One stack ran at a time. Columns: `+p50/+p99` is the added latency over the direct run at the same concurrency; `Non-2xx / failed` counts non-2xx responses plus connection failures (oha's "aborted due to deadline" at the end of each run is not counted); `Peak RSS` and `Avg CPU` are sampled once a second during the run (CPU is percent of one core; for LiteLLM it is the container, for the others the server process; "direct" is the mock itself).

## Results


### mode=json, mock latency=200 ms

| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |
|---|---|---|---|---|---|---|---|---|---|
| direct | 10 | 202.4 | 205.8 | - | - | 49 | 0 | 16 | 0 |
| direct | 50 | 202.9 | 210.5 | - | - | 247 | 0 | 6 | 1 |
| direct | 200 | 203.2 | 211.7 | - | - | 990 | 0 | 14 | 5 |
| direct | 500 | 203.6 | 217.1 | - | - | 2449 | 0 | 29 | 16 |
| gateway | 10 | 204.5 | 206.6 | 2.1 | 0.8 | 49 | 0 | 56 | 4 |
| gateway | 50 | 204.8 | 209.5 | 1.9 | -1.0 | 245 | 0 | 20 | 11 |
| gateway | 200 | 204.4 | 221.5 | 1.2 | 9.9 | 980 | 0 | 35 | 32 |
| gateway | 500 | 203.2 | 241.0 | -0.4 | 23.9 | 2450 | 0 | 67 | 50 |
| litellm | 10 | 300.1 | 4395.8 | 97.7 | 4190.0 | 26 | 0 | 1165 | 49 |
| litellm | 50 | 717.8 | 1073.5 | 514.9 | 863.0 | 73 | 0 | 1165 | 99 |
| litellm | 200 | 1313.1 | 5199.4 | 1109.9 | 4987.7 | 146 | 0 | 1174 | 100 |
| litellm | 500 | 1795.9 | 17149.6 | 1592.3 | 16932.5 | 155 | 0 | 1183 | 100 |
| litellm-4w | 50 | 19053.7 | 19476.3 | 18850.8 | 19265.8 | 7 | 0 | 3584 | 303 |
| litellm-4w | 200 | 2858.4 | 8244.0 | 2655.2 | 8032.4 | 71 | 0 | 3607 | 330 |
| litellm-4w | 500 | 3187.2 | 18701.8 | 2983.5 | 18484.7 | 93 | 0 | 3538 | 336 |

### mode=stream, mock latency=200 ms

| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |
|---|---|---|---|---|---|---|---|---|---|
| direct | 10 | 203.7 | 208.1 | - | - | 49 | 0 | 19 | 1 |
| direct | 50 | 205.6 | 217.2 | - | - | 242 | 0 | 7 | 5 |
| direct | 200 | 210.2 | 224.6 | - | - | 954 | 0 | 14 | 21 |
| direct | 500 | 219.5 | 241.3 | - | - | 2271 | 0 | 30 | 52 |
| gateway | 10 | 205.3 | 294.5 | 1.5 | 86.5 | 48 | 0 | 67 | 4 |
| gateway | 50 | 210.4 | 222.4 | 4.9 | 5.2 | 238 | 0 | 20 | 17 |
| gateway | 200 | 226.6 | 245.3 | 16.4 | 20.7 | 885 | 0 | 40 | 54 |
| gateway | 500 | 218.2 | 283.3 | -1.3 | 42.0 | 2285 | 0 | 80 | 127 |
| litellm | 10 | 361.1 | 6207.7 | 157.3 | 5999.6 | 20 | 0 | 1104 | 66 |
| litellm | 50 | 998.4 | 1638.7 | 792.9 | 1421.5 | 49 | 0 | 1104 | 100 |
| litellm | 200 | 4463.2 | 16823.2 | 4252.9 | 16598.6 | 41 | 0 | 1134 | 100 |
| litellm | 500 | 5000.8 | 19658.9 | 4781.3 | 19417.6 | 44 | 0 | 1153 | 100 |

### mode=json, mock latency=0 ms

| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |
|---|---|---|---|---|---|---|---|---|---|
| direct | 50 | 0.4 | 1.1 | - | - | 123351 | 0 | 21 | 338 |
| direct | 200 | 1.5 | 4.5 | - | - | 122259 | 0 | 12 | 355 |
| gateway | 50 | 1.8 | 4.4 | 1.4 | 3.2 | 26008 | 0 | 84 | 395 |
| gateway | 200 | 7.3 | 33.8 | 5.9 | 29.3 | 22939 | 0 | 51 | 331 |
| litellm | 50 | 443.6 | 4987.8 | 443.2 | 4986.6 | 89 | 0 | 1061 | 100 |
| litellm | 200 | 1622.3 | 8108.2 | 1620.8 | 8103.7 | 119 | 0 | 1069 | 100 |

### mode=json, mock latency=200 ms

| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |
|---|---|---|---|---|---|---|---|---|---|
| gateway-cache | 10 | 0.2 | 1.4 | -202.2 | -204.4 | 32488 | 0 | 42 | 277 |
| gateway-cache | 50 | 1.2 | 3.3 | -201.7 | -207.2 | 39114 | 0 | 24 | 317 |
| gateway-cache | 200 | 4.1 | 13.3 | -199.1 | -198.4 | 42951 | 0 | 35 | 319 |
| gateway-cache | 500 | 11.4 | 71.0 | -192.2 | -146.1 | 35686 | 0 | 58 | 251 |


(`litellm-4w` is LiteLLM with 4 workers; see caveats.)

## What the numbers say

* **Added latency at 200 ms upstream:** the gateway adds about 1-2 ms at p50 up to c=200 and is within noise at c=500; added p99 is roughly 1 ms at c=10 and 10-24 ms at c=200-500. Throughput matches the direct run at every concurrency (RPS is bound by concurrency / 200 ms), with zero non-2xx responses.
* **Throughput ceiling (0 ms upstream):** the gateway sustains about 23-26k RPS with 1.8 ms p50 at c=50. The mock itself does about 123k RPS, so this isolates gateway cost. LiteLLM (1 worker) reached about 90-120 RPS in the same test.
* **Memory:** gateway peak RSS 20-84 MB; LiteLLM about 1.1 GB (1 worker) and 3.5 GB with 4 workers.
* **Streaming:** added p50 is 1.5-16 ms and p99 5-86 ms; the gateway uses more CPU than in JSON mode (up to ~1.3 cores at c=500).
* **Cache hits:** a cache-hit request (exact cache, temperature 0) is served in 0.2 ms p50 at c=10 and 4 ms at c=200, 32-43k RPS, instead of the 200 ms upstream call.
* **LiteLLM:** it saturates one core (CPU ~100%) at c=50, so latency grows with queueing; at c=10 its p99 is 4.4 s (first-request warm-up effects in a 20 s run). With 4 workers the c=50 point was dominated by an anomalous multi-second queueing stall (p50 19 s) that I did not investigate; treat the `litellm-4w` rows as unreliable, not as LiteLLM's best case.

## Max sustained RPS before errors

With a 200 ms upstream, RPS equals concurrency / latency, so the highest load tested (c=500, about 2450 RPS) is the ceiling of this design, not of the gateway: the gateway had zero errors there. The 0 ms upstream run is the real throughput comparison (above). No point in the final runs produced non-2xx responses for any system.

## A bug the benchmark found

The first gateway run at c=500 produced 100k `503` responses. Root cause: a burst of 500 new upstream connections made some connects fail (macOS caps the loopback listen backlog at `kern.ipc.somaxconn=128`), and with a single target the circuit breaker (5 consecutive failures) opened for 30 s, so every request fast-failed. Two changes: the upstream connection pool now keeps up to 4096 idle connections per host (it was 256, below the tested concurrency, which forced connection churn), and the benchmark config raises `failure_threshold` for the benchmark only and warms the pools in steps. The first, invalid run was discarded and everything above was re-run. Worth knowing: with one target and the default breaker settings, a transient burst of connect errors can open the breaker; a failure-rate window with a minimum request volume would be more robust than consecutive failures.

## Caveats (read before quoting)

* Single run per point, 20 s each, on a laptop that also runs oha, the mock and (for LiteLLM) the Docker VM. p99 values are noisy; negative "added" values are noise.
* Differences in setup that favour the gateway: LiteLLM runs inside Docker Desktop's VM with its network hop through `host.docker.internal`; it runs 1 worker (default) while the gateway uses all cores; the gateway's CPU figures count only its own process.
* Differences that favour LiteLLM: it ran with no database and no spend/request logging, while the gateway wrote every request to SQLite and emitted a JSON log line per request. LiteLLM may be configurable for much higher throughput (more workers, tuned settings); I did not tune it beyond the 4-worker attempt.
* The mock is trivially cheap, so these numbers measure proxy overhead, not real provider behaviour. Real providers add TLS, longer first-byte times and rate limits.
* oha counts any HTTP response in its latency percentiles; because all reported runs had zero non-2xx responses, they are effectively 2xx-only.
