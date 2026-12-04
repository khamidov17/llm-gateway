//! Micro-benchmark: semantic cache lookup time, the old linear scan versus the
//! HNSW index, at several index sizes.
//!
//! Run: `cargo bench -p llm-gateway --bench semantic_lookup`
//! Env: `DIM` (default 384), `SIZES` (default "1000,100000"), `QUERIES` (default 200).
//!
//! The linear baseline below is the previous implementation (dot product over
//! every entry of the bucket, keep the best at or above the threshold). Vectors
//! are random unit vectors; half of the queries are noisy copies of stored
//! vectors (cache hits), half are unrelated (misses). Results are printed as a
//! markdown table; only lookups are timed in the "lookup" columns, index
//! construction is reported separately.

use llm_gateway::cache::ann::{AnnConfig, AnnIndex};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::time::{Duration, Instant};

const THRESHOLD: f32 = 0.95;

struct Entry {
    emb: Vec<f32>,
    value: usize,
    at: Instant,
}

/// The pre-HNSW implementation, verbatim in behaviour.
struct Linear {
    entries: Vec<Entry>,
    ttl: Duration,
}

impl Linear {
    fn lookup(&self, q: &[f32]) -> Option<usize> {
        self.entries
            .iter()
            .filter(|e| e.at.elapsed() < self.ttl && e.emb.len() == q.len())
            .map(|e| (dot(&e.emb, q), e))
            .filter(|(s, _)| *s >= THRESHOLD)
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, e)| e.value)
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn unit(rng: &mut StdRng, dim: usize) -> Vec<f32> {
    let v: Vec<f32> = (0..dim).map(|_| rng.gen_range(-1.0f32..1.0)).collect();
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.into_iter().map(|x| x / n).collect()
}

fn noisy(rng: &mut StdRng, v: &[f32], amount: f32) -> Vec<f32> {
    let w: Vec<f32> = v
        .iter()
        .map(|x| x + rng.gen_range(-amount..amount))
        .collect();
    let n = w.iter().map(|x| x * x).sum::<f32>().sqrt();
    w.into_iter().map(|x| x / n).collect()
}

fn pct(sorted: &[Duration], p: f64) -> Duration {
    sorted[((sorted.len() as f64 * p) as usize).min(sorted.len() - 1)]
}

fn us(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64() * 1e6)
}

fn main() {
    let dim: usize = std::env::var("DIM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(384);
    let queries: usize = std::env::var("QUERIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    let sizes: Vec<usize> = std::env::var("SIZES")
        .unwrap_or_else(|_| "1000,100000".into())
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    println!("semantic cache lookup, dim={dim}, {queries} queries per cell (half hits, half misses), threshold {THRESHOLD}");
    println!();
    println!("| entries | index | build total | lookup p50 us | lookup p99 us | lookup mean us | hit agreement with linear |");
    println!("|---|---|---|---|---|---|---|");
    for n in sizes {
        let mut rng = StdRng::seed_from_u64(42);
        let vs: Vec<Vec<f32>> = (0..n).map(|_| unit(&mut rng, dim)).collect();
        let qs: Vec<Vec<f32>> = (0..queries)
            .map(|i| {
                if i % 2 == 0 {
                    {
                        let j = rng.gen_range(0..n);
                        noisy(&mut rng, &vs[j], 0.01)
                    }
                } else {
                    unit(&mut rng, dim)
                }
            })
            .collect();

        let t = Instant::now();
        let now = Instant::now();
        let lin = Linear {
            entries: vs
                .iter()
                .enumerate()
                .map(|(i, v)| Entry {
                    emb: v.clone(),
                    value: i,
                    at: now,
                })
                .collect(),
            ttl: Duration::from_secs(3600),
        };
        let lin_build = t.elapsed();

        let t = Instant::now();
        let ann = AnnIndex::new(AnnConfig {
            max_entries: n + 1,
            ttl: Duration::from_secs(3600),
        });
        for (i, v) in vs.iter().enumerate() {
            ann.insert(v, i);
        }
        let ann_build = t.elapsed();

        // warm-up
        for q in qs.iter().take(5) {
            let _ = lin.lookup(q);
            let _ = ann.search(q, THRESHOLD);
        }

        let mut lin_t = Vec::new();
        let mut lin_res = Vec::new();
        for q in &qs {
            let t = Instant::now();
            let r = lin.lookup(q);
            lin_t.push(t.elapsed());
            lin_res.push(r);
        }
        let mut ann_t = Vec::new();
        let mut agree = 0;
        let mut hits = 0;
        for (q, want) in qs.iter().zip(&lin_res) {
            let t = Instant::now();
            let r = ann.search(q, THRESHOLD).map(|(_, v)| v);
            ann_t.push(t.elapsed());
            if want.is_some() {
                hits += 1;
                if r == *want {
                    agree += 1;
                }
            } else if r.is_some() {
                // a hit the linear scan did not find would be a false positive
                println!("note: ann hit where linear missed (n={n})");
            }
        }
        for (name, mut ts, build, agreement) in [
            ("linear (old)", lin_t, lin_build, "-".to_string()),
            ("HNSW (new)", ann_t, ann_build, format!("{agree}/{hits}")),
        ] {
            ts.sort();
            let mean = ts.iter().sum::<Duration>() / ts.len() as u32;
            println!(
                "| {n} | {name} | {:.2?} | {} | {} | {} | {agreement} |",
                build,
                us(pct(&ts, 0.5)),
                us(pct(&ts, 0.99)),
                us(mean)
            );
        }
    }
}
