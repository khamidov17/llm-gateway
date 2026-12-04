# Semantic cache lookup micro-benchmark

Raw output of `cargo bench -p llm-gateway --bench semantic_lookup` (release profile), Apple M2 laptop, load average 6-8 from other work (including a running Ollama server) while it ran, so absolute numbers and p99 are noisy. Single run.

semantic cache lookup, dim=384, 200 queries per cell (half hits, half misses), threshold 0.95

| entries | index | build total | lookup p50 us | lookup p99 us | lookup mean us | hit agreement with linear |
|---|---|---|---|---|---|---|
| 1000 | linear (old) | 241.21µs | 257.2 | 2195.0 | 286.9 | - |
| 1000 | HNSW (new) | 478.87ms | 486.5 | 723.5 | 489.2 | 100/100 |
| 100000 | linear (old) | 51.55ms | 26915.2 | 44223.7 | 27611.9 | - |
| 100000 | HNSW (new) | 280.74s | 8518.7 | 57014.7 | 10344.3 | 100/100 |
