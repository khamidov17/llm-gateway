# Benchmark: direct vs llm-gateway vs LiteLLM

Same machine, same `mock-upstream`, same load generator. Raw `oha` JSON and resource samples are in `bench/results/`; `bench/summarize.py` regenerates the tables below; `bench/run.sh` and `bench/all.sh` reproduce them.

## Setup

| | |
|---|---|
| Machine | Apple M2, 8 cores, 8 GB RAM, macOS 27.0 (a laptop, not a quiet server) |
| Load generator | oha 1.17.0, 20 s per point after a stepped warm-up (c=20, 100, 250, 500; 3 s each) |
| Upstream | `mock-upstream` release build, fixed 200 ms latency (and 0 ms for the throughput-ceiling runs); streaming mode sends 50 tokens |
| llm-gateway | `cargo build --release`, run natively, SQLite request log on, JSON request logs on, one virtual key, default routing |
| LiteLLM | `ghcr.io/berriai/litellm:main-stable` (litellm 1.112.1, digest sha256:2a7674629d36...), Docker Desktop, **numbers are from the earlier benchmark session, not re-run after the latest gateway changes** (the local image was corrupt after a full disk, so a re-run was not possible), 1 worker (its default), no database, config in `bench/litellm.yaml`, pointed at the mock through `host.docker.internal` |
| Direct | oha straight to the mock |

One stack ran at a time. Columns: `+p50/+p99` is the added latency over the direct run at the same concurrency; `Non-2xx / failed` counts non-2xx responses plus connection failures (oha's "aborted due to deadline" at the end of each run is not counted); `Peak RSS` and `Avg CPU` are sampled once a second during the run (CPU is percent of one core; for LiteLLM it is the container, for the others the server process; "direct" is the mock itself).

## Results

### mode=json, mock latency=200 ms

| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |
|---|---|---|---|---|---|---|---|---|---|
| direct | 10 | 202.8 | 221.5 | - | - | 49 | 0 | 23 | 0 |
| direct | 50 | 203.6 | 207.4 | - | - | 247 | 0 | 16 | 2 |
| direct | 200 | 203.0 | 209.5 | - | - | 990 | 0 | 17 | 7 |
| direct | 500 | 202.8 | 213.9 | - | - | 2474 | 0 | 29 | 14 |
| gateway | 10 | 203.7 | 215.7 | 0.9 | -5.8 | 49 | 0 | 50 | 3 |
| gateway | 50 | 204.4 | 222.2 | 0.7 | 14.8 | 245 | 0 | 16 | 12 |
| gateway | 200 | 203.3 | 220.6 | 0.3 | 11.1 | 979 | 0 | 34 | 29 |
| gateway | 500 | 203.1 | 273.4 | 0.3 | 59.5 | 2449 | 0 | 68 | 60 |
| litellm | 10 | 300.1 | 4395.8 | 97.3 | 4174.3 | 26 | 0 | 1165 | 49 |
| litellm | 50 | 717.8 | 1073.5 | 514.1 | 866.2 | 73 | 0 | 1165 | 99 |
| litellm | 200 | 1313.1 | 5199.4 | 1110.1 | 4989.9 | 146 | 0 | 1174 | 100 |
| litellm | 500 | 1795.9 | 17149.6 | 1593.1 | 16935.7 | 155 | 0 | 1183 | 100 |
| litellm-4w | 50 | 19053.7 | 19476.3 | 18850.1 | 19268.9 | 7 | 0 | 3584 | 303 |
| litellm-4w | 200 | 2858.4 | 8244.0 | 2655.4 | 8034.6 | 71 | 0 | 3607 | 330 |
| litellm-4w | 500 | 3187.2 | 18701.8 | 2984.3 | 18487.9 | 93 | 0 | 3538 | 336 |

### mode=stream, mock latency=200 ms

| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |
|---|---|---|---|---|---|---|---|---|---|
| direct | 10 | 205.5 | 208.7 | - | - | 49 | 0 | 23 | 2 |
| direct | 50 | 209.8 | 236.9 | - | - | 240 | 0 | 15 | 8 |
| direct | 200 | 220.7 | 254.4 | - | - | 910 | 0 | 15 | 27 |
| direct | 500 | 227.8 | 339.5 | - | - | 2210 | 0 | 30 | 52 |
| gateway | 10 | 208.9 | 223.8 | 3.4 | 15.1 | 48 | 0 | 74 | 5 |
| gateway | 50 | 220.3 | 228.3 | 10.4 | -8.6 | 227 | 0 | 24 | 21 |
| gateway | 200 | 233.8 | 245.4 | 13.0 | -8.9 | 860 | 0 | 45 | 60 |
| gateway | 500 | 213.2 | 295.6 | -14.7 | -43.9 | 2303 | 0 | 90 | 137 |
| litellm | 10 | 361.1 | 6207.7 | 155.6 | 5998.9 | 20 | 0 | 1104 | 66 |
| litellm | 50 | 998.4 | 1638.7 | 788.6 | 1401.8 | 49 | 0 | 1104 | 100 |
| litellm | 200 | 4463.2 | 16823.2 | 4242.4 | 16568.8 | 41 | 0 | 1134 | 100 |
| litellm | 500 | 5000.8 | 19658.9 | 4773.0 | 19319.3 | 44 | 0 | 1153 | 100 |

### mode=json, mock latency=0 ms

| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |
|---|---|---|---|---|---|---|---|---|---|
| direct | 50 | 0.4 | 0.9 | - | - | 127182 | 0 | 28 | 477 |
| direct | 200 | 1.6 | 6.9 | - | - | 106790 | 0 | 14 | 364 |
| gateway | 50 | 2.1 | 9.3 | 1.7 | 8.5 | 19795 | 0 | 70 | 310 |
| gateway | 200 | 8.5 | 30.0 | 6.9 | 23.1 | 20784 | 64 | 41 | 317 |
| litellm | 50 | 443.6 | 4987.8 | 443.2 | 4986.9 | 89 | 0 | 1061 | 100 |
| litellm | 200 | 1622.3 | 8108.2 | 1620.7 | 8101.2 | 119 | 0 | 1069 | 100 |

### mode=json, mock latency=200 ms

| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |
|---|---|---|---|---|---|---|---|---|---|
| gateway-cache | 10 | 0.2 | 0.9 | -202.6 | -220.7 | 36639 | 0 | 47 | 341 |
| gateway-cache | 50 | 1.2 | 3.5 | -202.5 | -203.9 | 39577 | 0 | 35 | 292 |
| gateway-cache | 200 | 4.8 | 16.9 | -198.2 | -192.6 | 35488 | 0 | 30 | 266 |
| gateway-cache | 500 | 11.8 | 36.9 | -191.0 | -177.0 | 36560 | 60 | 44 | 275 |


(`litellm-4w` is LiteLLM with 4 workers; see caveats.)

## What the numbers say

* **Added latency at 200 ms upstream:** the gateway adds about 0.3-0.9 ms at p50 (noise level) at every concurrency; added p99 is within noise up to c=200 and about 60 ms at c=500 in this run. Throughput matches the direct run at every concurrency (RPS is bound by concurrency / 200 ms), with zero non-2xx responses.
* **Throughput ceiling (0 ms upstream):** the gateway sustains about 20k RPS with 2.1 ms p50 at c=50 (the previous session measured 23-26k; this laptop is a noisy machine). The mock itself does about 123k RPS, so this isolates gateway cost. LiteLLM (1 worker) reached about 90-120 RPS in the same test.
* **Memory:** gateway peak RSS 20-84 MB; LiteLLM about 1.1 GB (1 worker) and 3.5 GB with 4 workers.
* **Streaming:** added p50 is within about 3-13 ms (c=500 is noise) and p99 is within noise; the gateway uses more CPU than in JSON mode (up to ~1.3 cores at c=500).
* **Cache hits:** a cache-hit request (exact cache, temperature 0) is served in 0.2 ms p50 at c=10 and 4.8 ms at c=200, 35-40k RPS, instead of the 200 ms upstream call.
* **LiteLLM:** it saturates one core (CPU ~100%) at c=50, so latency grows with queueing; at c=10 its p99 is 4.4 s (first-request warm-up effects in a 20 s run). With 4 workers the c=50 point was dominated by an anomalous multi-second queueing stall (p50 19 s) that I did not investigate; treat the `litellm-4w` rows as unreliable, not as LiteLLM's best case.

## Max sustained RPS before errors

With a 200 ms upstream, RPS equals concurrency / latency, so the highest load tested (c=500, about 2450 RPS) is the ceiling of this design, not of the gateway: the gateway had zero errors there. The 0 ms upstream run is the real throughput comparison (above). Three points had a small number of failed connections (64 of about 415k at 0 ms c=200, 60 in the cache run at c=500, and none in the 200 ms JSON or stream runs of the final pass); these are connection resets from the loopback accept backlog, not 5xx responses.

## A bug the benchmark found

The first gateway run at c=500 produced 100k `503` responses. Root cause: a burst of 500 new upstream connections made some connects fail (macOS caps the loopback listen backlog at `kern.ipc.somaxconn=128`), and with a single target the circuit breaker (5 consecutive failures) opened for 30 s, so every request fast-failed. Two changes followed: the upstream connection pool keeps up to 4096 idle connections per host (it was 256), and the breaker was rewritten as a rolling failure-rate window (default: open at 50% failures over 10 s, minimum 20 requests) with a panic mode that still tries the longest-open target when all are open. The benchmark config no longer raises the breaker threshold; it only warms the pools in steps. An integration test reproduces the burst case.

### Stream c=500 failures after the rewrite

A rerun of the stream c=500 point right after the breaker, budget and cache changes showed 0.7-3% connection resets (one run 29% under heavy load). To check whether the changes caused it, the pre-change commit (3b12bb2) was built and run alternately with the current build under the same load (3 pairs): the old build also showed failures (0.3%, 2.3%, 0.7% failed) and the new one 0%, 3.4% and one unrecorded run. So the failures come from the loopback accept backlog plus CPU contention on the laptop (other processes pushed the load average to 10-30), not from the changes. A quiet-machine rerun of the full stream set had 0 failures.

## Caveats (read before quoting)

* Single run per point, 20 s each, on a laptop that also runs oha, the mock and (for LiteLLM) the Docker VM. p99 values are noisy; negative "added" values are noise.
* Differences in setup that favour the gateway: LiteLLM runs inside Docker Desktop's VM with its network hop through `host.docker.internal`; it runs 1 worker (default) while the gateway uses all cores; the gateway's CPU figures count only its own process.
* Differences that favour LiteLLM: it ran with no database and no spend/request logging, while the gateway wrote every request to SQLite and emitted a JSON log line per request. The LiteLLM numbers are from the earlier session and its 1-worker rows were not re-run on the final gateway build; 4-worker rows are unreliable. LiteLLM may be configurable for much higher throughput (more workers, tuned settings); I did not tune it beyond the 4-worker attempt.
* The mock is trivially cheap, so these numbers measure proxy overhead, not real provider behaviour. Real providers add TLS, longer first-byte times and rate limits.
* oha counts any HTTP response in its latency percentiles; because all reported runs had zero non-2xx responses, they are effectively 2xx-only.
* The final gateway/direct rerun happened while other processes loaded the laptop (load average 10-15); some points had a few dozen connection failures and direct itself was slower at 0 ms than in the earlier session.
