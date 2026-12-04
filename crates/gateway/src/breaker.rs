//! Per-target circuit breaker (closed / open / half-open). Time is injected so
//! the state machine is deterministic in tests.

use crate::config::BreakerConfig;
use crate::pipeline::BreakerState;
use parking_lot::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Inner {
    state: BreakerState,
    consecutive_failures: u32,
    opened_at: Option<Instant>,
    probes_in_flight: u32,
}

#[derive(Debug)]
pub struct Breaker {
    cfg: BreakerConfig,
    inner: Mutex<Inner>,
}

/// Result of asking the breaker for permission to send a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permit {
    Allowed,
    /// Allowed as a half-open probe; the caller must report the outcome.
    Probe,
    Denied,
}

impl Breaker {
    pub fn new(cfg: BreakerConfig) -> Self {
        Self {
            cfg,
            inner: Mutex::new(Inner {
                state: BreakerState::Closed,
                consecutive_failures: 0,
                opened_at: None,
                probes_in_flight: 0,
            }),
        }
    }

    fn open_for(&self) -> Duration {
        Duration::from_millis(self.cfg.open_ms)
    }

    /// Current state, accounting for an elapsed open period.
    pub fn state(&self, now: Instant) -> BreakerState {
        let g = self.inner.lock();
        match (g.state, g.opened_at) {
            (BreakerState::Open, Some(t)) if now.duration_since(t) >= self.open_for() => {
                BreakerState::HalfOpen
            }
            (s, _) => s,
        }
    }

    /// Ask to send a request. Returns the permit and the new state if it changed.
    pub fn acquire(&self, now: Instant) -> (Permit, Option<BreakerState>) {
        let mut g = self.inner.lock();
        let mut changed = None;
        if g.state == BreakerState::Open {
            match g.opened_at {
                Some(t) if now.duration_since(t) >= self.open_for() => {
                    g.state = BreakerState::HalfOpen;
                    g.probes_in_flight = 0;
                    changed = Some(BreakerState::HalfOpen);
                }
                _ => return (Permit::Denied, None),
            }
        }
        match g.state {
            BreakerState::Closed => (Permit::Allowed, changed),
            BreakerState::HalfOpen => {
                if g.probes_in_flight < self.cfg.half_open_probes {
                    g.probes_in_flight += 1;
                    (Permit::Probe, changed)
                } else {
                    (Permit::Denied, changed)
                }
            }
            BreakerState::Open => (Permit::Denied, None),
        }
    }

    pub fn on_success(&self, permit: Permit) -> Option<BreakerState> {
        let mut g = self.inner.lock();
        g.consecutive_failures = 0;
        if permit == Permit::Probe {
            g.probes_in_flight = g.probes_in_flight.saturating_sub(1);
        }
        if g.state == BreakerState::HalfOpen {
            g.state = BreakerState::Closed;
            g.opened_at = None;
            g.probes_in_flight = 0;
            return Some(BreakerState::Closed);
        }
        None
    }

    pub fn on_failure(&self, permit: Permit, now: Instant) -> Option<BreakerState> {
        let mut g = self.inner.lock();
        if permit == Permit::Probe {
            g.probes_in_flight = g.probes_in_flight.saturating_sub(1);
        }
        match g.state {
            BreakerState::HalfOpen => {
                g.state = BreakerState::Open;
                g.opened_at = Some(now);
                Some(BreakerState::Open)
            }
            BreakerState::Closed => {
                g.consecutive_failures += 1;
                if g.consecutive_failures >= self.cfg.failure_threshold {
                    g.state = BreakerState::Open;
                    g.opened_at = Some(now);
                    Some(BreakerState::Open)
                } else {
                    None
                }
            }
            BreakerState::Open => None,
        }
    }

    /// Release a probe slot without judging the target (e.g. client cancelled).
    pub fn release(&self, permit: Permit) {
        if permit == Permit::Probe {
            let mut g = self.inner.lock();
            g.probes_in_flight = g.probes_in_flight.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> BreakerConfig {
        BreakerConfig {
            failure_threshold: 3,
            open_ms: 1000,
            half_open_probes: 1,
        }
    }

    #[test]
    fn opens_after_threshold_then_half_opens_then_closes() {
        let b = Breaker::new(cfg());
        let t0 = Instant::now();
        for _ in 0..2 {
            let (p, _) = b.acquire(t0);
            assert_eq!(p, Permit::Allowed);
            assert_eq!(b.on_failure(p, t0), None);
        }
        let (p, _) = b.acquire(t0);
        assert_eq!(b.on_failure(p, t0), Some(BreakerState::Open));
        assert_eq!(b.acquire(t0).0, Permit::Denied);
        assert_eq!(b.state(t0), BreakerState::Open);

        let t1 = t0 + Duration::from_millis(1001);
        assert_eq!(b.state(t1), BreakerState::HalfOpen);
        let (p, ch) = b.acquire(t1);
        assert_eq!((p, ch), (Permit::Probe, Some(BreakerState::HalfOpen)));
        // only one probe at a time
        assert_eq!(b.acquire(t1).0, Permit::Denied);
        assert_eq!(b.on_success(p), Some(BreakerState::Closed));
        assert_eq!(b.acquire(t1).0, Permit::Allowed);
    }

    #[test]
    fn failed_probe_reopens() {
        let b = Breaker::new(cfg());
        let t0 = Instant::now();
        for _ in 0..3 {
            let (p, _) = b.acquire(t0);
            b.on_failure(p, t0);
        }
        let t1 = t0 + Duration::from_millis(1500);
        let (p, _) = b.acquire(t1);
        assert_eq!(p, Permit::Probe);
        assert_eq!(b.on_failure(p, t1), Some(BreakerState::Open));
        assert_eq!(b.acquire(t1).0, Permit::Denied);
        assert_eq!(b.acquire(t1 + Duration::from_millis(1001)).0, Permit::Probe);
    }

    #[test]
    fn success_resets_consecutive_failures() {
        let b = Breaker::new(cfg());
        let t = Instant::now();
        for _ in 0..2 {
            let (p, _) = b.acquire(t);
            b.on_failure(p, t);
        }
        let (p, _) = b.acquire(t);
        b.on_success(p);
        for _ in 0..2 {
            let (p, _) = b.acquire(t);
            assert_eq!(b.on_failure(p, t), None);
        }
        assert_eq!(b.state(t), BreakerState::Closed);
    }
}
