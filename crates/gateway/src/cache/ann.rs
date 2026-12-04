//! In-memory approximate nearest neighbour index (HNSW via `hnsw_rs`) for one
//! semantic-cache bucket, with TTL and capacity eviction.
//!
//! `hnsw_rs` cannot delete points, so eviction is done with tombstones: an
//! evicted or expired entry stays in the graph but is filtered out of every
//! search, and the graph is rebuilt from the live entries once the dead ones
//! outnumber them. Entries are evicted oldest-first (insertion order), which
//! is also expiry order, so expiry only ever pops from the front.
//!
//! Search is approximate (HNSW), so a very close match can in rare cases be
//! missed; `tests::recall_against_brute_force` measures that on random data.

use hnsw_rs::prelude::{DistCosine, Hnsw};
use parking_lot::RwLock;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Neighbours per node (HNSW `M`).
const M: usize = 16;
const MAX_LAYER: usize = 16;
const EF_CONSTRUCTION: usize = 100;
const EF_SEARCH: usize = 64;
/// Do not bother rebuilding the graph for fewer dead points than this.
const MIN_DEAD_FOR_REBUILD: usize = 32;

#[derive(Debug, Clone, Copy)]
pub struct AnnConfig {
    /// Maximum live entries; the oldest is evicted beyond this.
    pub max_entries: usize,
    pub ttl: Duration,
}

struct Slot<V> {
    emb: Vec<f32>,
    value: Option<V>,
    at: Instant,
}

struct Inner<V> {
    hnsw: Hnsw<'static, f32, DistCosine>,
    slots: Vec<Slot<V>>,
    /// Live slot ids, oldest first.
    order: VecDeque<usize>,
    dim: usize,
}

pub struct AnnIndex<V> {
    cfg: AnnConfig,
    inner: RwLock<Inner<V>>,
}

fn new_graph(max_entries: usize) -> Hnsw<'static, f32, DistCosine> {
    Hnsw::new(
        M,
        max_entries.clamp(16, 1024),
        MAX_LAYER,
        EF_CONSTRUCTION,
        DistCosine,
    )
}

impl<V: Clone + Send + Sync> AnnIndex<V> {
    pub fn new(cfg: AnnConfig) -> Self {
        let cfg = AnnConfig {
            max_entries: cfg.max_entries.max(1),
            ..cfg
        };
        Self {
            inner: RwLock::new(Inner {
                hnsw: new_graph(cfg.max_entries),
                slots: Vec::new(),
                order: VecDeque::new(),
                dim: 0,
            }),
            cfg,
        }
    }

    /// Live (not evicted, not expired) entries, as of `now`.
    pub fn len_at(&self, now: Instant) -> usize {
        let g = self.inner.read();
        g.order
            .iter()
            .filter(|&&i| now.duration_since(g.slots[i].at) < self.cfg.ttl)
            .count()
    }

    pub fn len(&self) -> usize {
        self.len_at(Instant::now())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Slots held in memory including tombstones (for tests and diagnostics).
    pub fn allocated(&self) -> usize {
        self.inner.read().slots.len()
    }

    pub fn insert(&self, emb: &[f32], value: V) {
        self.insert_at(emb, value, Instant::now());
    }

    pub fn insert_at(&self, emb: &[f32], value: V, now: Instant) {
        if emb.is_empty() {
            return;
        }
        let mut g = self.inner.write();
        if g.dim == 0 {
            g.dim = emb.len();
        } else if g.dim != emb.len() {
            return;
        }
        self.expire(&mut g, now);
        while g.order.len() >= self.cfg.max_entries {
            Self::evict_oldest(&mut g);
        }
        let id = g.slots.len();
        g.hnsw.insert((emb, id));
        g.slots.push(Slot {
            emb: emb.to_vec(),
            value: Some(value),
            at: now,
        });
        g.order.push_back(id);
        let dead = g.slots.len() - g.order.len();
        if dead >= MIN_DEAD_FOR_REBUILD && dead >= g.order.len() {
            self.rebuild(&mut g);
        }
    }

    /// Best live entry with cosine similarity >= `threshold`, with its similarity.
    pub fn search(&self, emb: &[f32], threshold: f32) -> Option<(f32, V)> {
        self.search_at(emb, threshold, Instant::now())
    }

    pub fn search_at(&self, emb: &[f32], threshold: f32, now: Instant) -> Option<(f32, V)> {
        let g = self.inner.read();
        if g.order.is_empty() || g.dim != emb.len() {
            return None;
        }
        let ttl = self.cfg.ttl;
        let live = |id: &usize| {
            g.slots
                .get(*id)
                .is_some_and(|s| s.value.is_some() && now.duration_since(s.at) < ttl)
        };
        let hits = g.hnsw.search_filter(emb, 2, EF_SEARCH, Some(&live));
        let best = hits
            .into_iter()
            .min_by(|a, b| a.distance.total_cmp(&b.distance))?;
        let sim = 1.0 - best.distance;
        if sim < threshold {
            return None;
        }
        g.slots[best.d_id].value.clone().map(|v| (sim, v))
    }

    fn expire(&self, g: &mut Inner<V>, now: Instant) {
        while let Some(&front) = g.order.front() {
            if now.duration_since(g.slots[front].at) >= self.cfg.ttl {
                Self::evict_oldest(g);
            } else {
                break;
            }
        }
    }

    fn evict_oldest(g: &mut Inner<V>) {
        if let Some(id) = g.order.pop_front() {
            g.slots[id].value = None;
            g.slots[id].emb = Vec::new();
        }
    }

    fn rebuild(&self, g: &mut Inner<V>) {
        let old = std::mem::take(&mut g.slots);
        let hnsw = new_graph(self.cfg.max_entries);
        let mut slots = Vec::with_capacity(g.order.len());
        let mut order = VecDeque::with_capacity(g.order.len());
        for &i in &g.order {
            let s = &old[i];
            if s.value.is_none() {
                continue;
            }
            let id = slots.len();
            hnsw.insert((&s.emb, id));
            order.push_back(id);
            slots.push(Slot {
                emb: s.emb.clone(),
                value: s.value.clone(),
                at: s.at,
            });
        }
        g.hnsw = hnsw;
        g.slots = slots;
        g.order = order;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn cfg(max: usize, ttl_ms: u64) -> AnnConfig {
        AnnConfig {
            max_entries: max,
            ttl: Duration::from_millis(ttl_ms),
        }
    }

    fn unit(rng: &mut StdRng, dim: usize) -> Vec<f32> {
        let v: Vec<f32> = (0..dim).map(|_| rng.gen_range(-1.0..1.0)).collect();
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.into_iter().map(|x| x / n).collect()
    }

    #[test]
    fn finds_exact_and_near_matches_and_rejects_far_ones() {
        let ix = AnnIndex::new(cfg(100, 60_000));
        ix.insert(&[1.0, 0.0, 0.0], "france");
        ix.insert(&[0.6, 0.8, 0.0], "spain");
        let (s, v) = ix.search(&[1.0, 0.0, 0.0], 0.95).unwrap();
        assert_eq!(v, "france");
        assert!(s > 0.999);
        // paraphrase (cos about 0.999) above threshold
        assert_eq!(ix.search(&[0.99, 0.05, 0.0], 0.95).unwrap().1, "france");
        // orthogonal: no hit
        assert!(ix.search(&[0.0, 0.0, 1.0], 0.95).is_none());
        // wrong dimension: no hit, no panic
        assert!(ix.search(&[1.0, 0.0], 0.95).is_none());
        // empty index
        let empty: AnnIndex<u8> = AnnIndex::new(cfg(10, 1000));
        assert!(empty.search(&[1.0, 0.0], 0.0).is_none());
    }

    #[test]
    fn ttl_expires_entries() {
        let ix = AnnIndex::new(cfg(100, 1000));
        let t0 = Instant::now();
        ix.insert_at(&[1.0, 0.0], 1, t0);
        assert!(ix
            .search_at(&[1.0, 0.0], 0.9, t0 + Duration::from_millis(999))
            .is_some());
        assert!(ix
            .search_at(&[1.0, 0.0], 0.9, t0 + Duration::from_millis(1000))
            .is_none());
        assert_eq!(ix.len_at(t0 + Duration::from_millis(1000)), 0);
        // inserting later drops the expired entry from memory accounting
        ix.insert_at(&[0.0, 1.0], 2, t0 + Duration::from_millis(1500));
        assert_eq!(ix.len_at(t0 + Duration::from_millis(1500)), 1);
        assert!(ix
            .search_at(&[1.0, 0.0], 0.9, t0 + Duration::from_millis(1500))
            .is_none());
        assert_eq!(
            ix.search_at(&[0.0, 1.0], 0.9, t0 + Duration::from_millis(1500))
                .unwrap()
                .1,
            2
        );
    }

    #[test]
    fn capacity_evicts_oldest_first() {
        let ix = AnnIndex::new(cfg(3, 60_000));
        for (i, e) in [[1.0, 0.0], [0.0, 1.0], [-1.0, 0.0], [0.0, -1.0]]
            .iter()
            .enumerate()
        {
            ix.insert(e, i);
        }
        assert_eq!(ix.len(), 3);
        // entry 0 (the oldest) is gone, the others remain
        assert!(ix.search(&[1.0, 0.0], 0.9).is_none());
        assert_eq!(ix.search(&[0.0, 1.0], 0.9).unwrap().1, 1);
        assert_eq!(ix.search(&[-1.0, 0.0], 0.9).unwrap().1, 2);
        assert_eq!(ix.search(&[0.0, -1.0], 0.9).unwrap().1, 3);
    }

    #[test]
    fn rebuild_compacts_tombstones_and_keeps_live_entries() {
        let mut rng = StdRng::seed_from_u64(3);
        let ix = AnnIndex::new(cfg(50, 60_000));
        let vs: Vec<Vec<f32>> = (0..400).map(|_| unit(&mut rng, 16)).collect();
        for (i, v) in vs.iter().enumerate() {
            ix.insert(v, i);
        }
        assert_eq!(ix.len(), 50);
        // memory stays bounded: live (50) + at most as many tombstones as live
        assert!(
            ix.allocated() <= 50 + 50 + 1,
            "allocated {}",
            ix.allocated()
        );
        // the last 50 are still findable, older ones are not
        for (i, v) in vs.iter().enumerate().skip(350) {
            assert_eq!(ix.search(v, 0.999).map(|r| r.1), Some(i), "entry {i}");
        }
        for (i, v) in vs.iter().enumerate().take(300) {
            assert!(ix.search(v, 0.999).is_none(), "entry {i} should be evicted");
        }
    }

    #[test]
    fn recall_against_brute_force() {
        let mut rng = StdRng::seed_from_u64(11);
        let dim = 64;
        let n = 3000;
        let ix = AnnIndex::new(cfg(n, 60_000));
        let vs: Vec<Vec<f32>> = (0..n).map(|_| unit(&mut rng, dim)).collect();
        for (i, v) in vs.iter().enumerate() {
            ix.insert(v, i);
        }
        // queries are noisy copies of stored vectors (the semantic-cache use case)
        let mut found = 0;
        let queries = 300;
        for q in 0..queries {
            let target = (q * 7) % n;
            let noisy: Vec<f32> = vs[target]
                .iter()
                .map(|x| x + rng.gen_range(-0.01..0.01))
                .collect();
            if let Some((_, v)) = ix.search(&noisy, 0.95) {
                if v == target {
                    found += 1;
                }
            }
        }
        let recall = found as f64 / queries as f64;
        assert!(recall >= 0.97, "recall {recall}");
    }

    #[test]
    fn concurrent_readers_and_writer() {
        let ix = std::sync::Arc::new(AnnIndex::new(cfg(200, 60_000)));
        let mut rng = StdRng::seed_from_u64(5);
        let vs: std::sync::Arc<Vec<Vec<f32>>> =
            std::sync::Arc::new((0..500).map(|_| unit(&mut rng, 8)).collect());
        let w = {
            let (ix, vs) = (ix.clone(), vs.clone());
            std::thread::spawn(move || {
                for (i, v) in vs.iter().enumerate() {
                    ix.insert(v, i);
                }
            })
        };
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (ix, vs) = (ix.clone(), vs.clone());
                std::thread::spawn(move || {
                    for v in vs.iter() {
                        let _ = ix.search(v, 0.99);
                    }
                })
            })
            .collect();
        w.join().unwrap();
        readers.into_iter().for_each(|r| r.join().unwrap());
        assert_eq!(ix.len(), 200);
    }
}
