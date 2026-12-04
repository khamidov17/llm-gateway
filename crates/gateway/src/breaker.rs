//! Per-target circuit breaker (closed / open / half-open) driven by a failure
//! rate over a rolling time window, with an optional "panic" bypass.
//!
//! * Closed: every outcome is recorded in a ring of time buckets covering
//!   `window_ms`. The breaker opens when the window holds at least
//!   `min_requests` outcomes and the failure share is at least
//!   `failure_rate_threshold`. A short burst of errors inside a healthy stream
//!   (or on a target with very little traffic) therefore does not open it.
//! * Open: requests are denied for `open_ms`, then the breaker goes half-open.
//! * Half-open: up to `half_open_probes` requests are let through; a success
//!   closes the breaker, a failure re-opens it.
//! * Panic: when every target of an alias is unavailable the executor still
//!   sends the request to the target that was opened longest ago (see
//!   `Permit::Panic`), like Envoy's panic threshold, instead of failing
//!   everything while the targets may already have recovered.
//!
//! Time is injected so the state machine is deterministic in tests.

use crate::config::BreakerConfig;
use crate::pipeline::BreakerState;
use parking_lot::Mutex;
use std::time::{Duration, Instant};

/// The rolling window is split into this many buckets.
const BUCKETS: usize = 10;

#[derive(Debug, Clone, Copy, Default)]
struct Bucket {
    /// Absolute bucket index (time since the breaker was created / bucket width).
    idx: u64,
    ok: u32,
    fail: u32,
}

#[derive(Debug)]
struct Inner {
    state: BreakerState,
    buckets: [Bucket; BUCKETS],
    opened_at: Option<Instant>,
    probes_in_flight: u32,
}

#[derive(Debug)]
pub struct Breaker {
    cfg: BreakerConfig,
    base: Instant,
    inner: Mutex<Inner>,
}

/// Result of asking the breaker for permission to send a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permit {
    Allowed,
    /// Allowed as a half-open probe; the caller must report the outcome.
    Probe,
    /// Sent although the breaker is open because every target of the alias is
    /// unavailable. A success closes the breaker; a failure changes nothing.
    Panic,
    Denied,
}

impl Breaker {
    pub fn new(cfg: BreakerConfig) -> Self {
        Self::new_at(cfg, Instant::now())
    }

    /// Like `new` with an explicit time origin (tests).
    pub fn new_at(cfg: BreakerConfig, base: Instant) -> Self {
        Self {
            cfg,
            base,
            inner: Mutex::new(Inner {
                state: BreakerState::Closed,
                buckets: [Bucket::default(); BUCKETS],
                opened_at: None,
                probes_in_flight: 0,
            }),
        }
    }

    fn open_for(&self) -> Duration {
        Duration::from_millis(self.cfg.open_ms)
    }

    fn bucket_width_ms(&self) -> u64 {
        (self.cfg.window_ms / BUCKETS as u64).max(1)
    }

    fn bucket_idx(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.base).as_millis() as u64 / self.bucket_width_ms()
    }

    /// Record one outcome and return (ok, fail) totals inside the window.
    fn record(&self, g: &mut Inner, now: Instant, failed: bool) -> (u32, u32) {
        let idx = self.bucket_idx(now);
        let slot = &mut g.buckets[(idx % BUCKETS as u64) as usize];
        if slot.idx != idx {
            *slot = Bucket {
                idx,
                ok: 0,
                fail: 0,
            };
        }
        if failed {
            slot.fail += 1;
        } else {
            slot.ok += 1;
        }
        Self::totals(g, idx)
    }

    fn totals(g: &Inner, idx: u64) -> (u32, u32) {
        let oldest = idx.saturating_sub(BUCKETS as u64 - 1);
        g.buckets
            .iter()
            .filter(|b| b.idx >= oldest && b.idx <= idx)
            .fold((0, 0), |(o, f), b| (o + b.ok, f + b.fail))
    }

    fn reset_window(g: &mut Inner) {
        g.buckets = [Bucket::default(); BUCKETS];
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

    /// Whether `acquire` would currently refuse a request (open within its
    /// open period, or half-open with every probe slot taken).
    pub fn is_blocking(&self, now: Instant) -> bool {
        let g = self.inner.lock();
        match g.state {
            BreakerState::Closed => false,
            BreakerState::Open => g
                .opened_at
                .is_some_and(|t| now.duration_since(t) < self.open_for()),
            BreakerState::HalfOpen => g.probes_in_flight >= self.cfg.half_open_probes,
        }
    }

    /// When the breaker last opened; used to pick the panic target.
    pub fn opened_at(&self) -> Option<Instant> {
        self.inner.lock().opened_at
    }

    /// `(ok, failed)` counts currently inside the window (for diagnostics).
    pub fn window(&self, now: Instant) -> (u32, u32) {
        let g = self.inner.lock();
        Self::totals(&g, self.bucket_idx(now))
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

    pub fn on_success(&self, permit: Permit, now: Instant) -> Option<BreakerState> {
        let mut g = self.inner.lock();
        if permit == Permit::Probe {
            g.probes_in_flight = g.probes_in_flight.saturating_sub(1);
        }
        match g.state {
            BreakerState::Closed => {
                self.record(&mut g, now, false);
                None
            }
            // A probe (or a panic request, which proves the target works again) closes it.
            BreakerState::HalfOpen | BreakerState::Open
                if matches!(permit, Permit::Probe | Permit::Panic) =>
            {
                g.state = BreakerState::Closed;
                g.opened_at = None;
                g.probes_in_flight = 0;
                Self::reset_window(&mut g);
                Some(BreakerState::Closed)
            }
            _ => None,
        }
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
                Self::reset_window(&mut g);
                Some(BreakerState::Open)
            }
            BreakerState::Closed => {
                let (ok, fail) = self.record(&mut g, now, true);
                let total = ok + fail;
                if total >= self.cfg.min_requests.max(1)
                    && f64::from(fail) / f64::from(total) >= self.cfg.failure_rate_threshold
                {
                    g.state = BreakerState::Open;
                    g.opened_at = Some(now);
                    Self::reset_window(&mut g);
                    Some(BreakerState::Open)
                } else {
                    None
                }
            }
            // Failed panic requests do not extend the open period.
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
            failure_rate_threshold: 0.5,
            min_requests: 4,
            window_ms: 10_000,
            open_ms: 1000,
            half_open_probes: 1,
            panic_mode: true,
            failure_threshold: None,
        }
    }

    fn fail(b: &Breaker, t: Instant) -> Option<BreakerState> {
        let (p, _) = b.acquire(t);
        assert_eq!(p, Permit::Allowed);
        b.on_failure(p, t)
    }

    fn ok(b: &Breaker, t: Instant) {
        let (p, _) = b.acquire(t);
        assert_eq!(p, Permit::Allowed);
        b.on_success(p, t);
    }

    #[test]
    fn opens_at_rate_and_volume_then_half_opens_then_closes() {
        let t0 = Instant::now();
        let b = Breaker::new_at(cfg(), t0);
        // 3 failures: rate 100% but below min_requests (4)
        for _ in 0..3 {
            assert_eq!(fail(&b, t0), None);
        }
        assert_eq!(fail(&b, t0), Some(BreakerState::Open));
        assert_eq!(b.acquire(t0).0, Permit::Denied);
        assert_eq!(b.state(t0), BreakerState::Open);
        assert!(b.is_blocking(t0));

        let t1 = t0 + Duration::from_millis(1001);
        assert_eq!(b.state(t1), BreakerState::HalfOpen);
        let (p, ch) = b.acquire(t1);
        assert_eq!((p, ch), (Permit::Probe, Some(BreakerState::HalfOpen)));
        // only one probe at a time
        assert_eq!(b.acquire(t1).0, Permit::Denied);
        assert!(b.is_blocking(t1));
        assert_eq!(b.on_success(p, t1), Some(BreakerState::Closed));
        assert_eq!(b.acquire(t1).0, Permit::Allowed);
        // the window was cleared when it closed
        assert_eq!(b.window(t1), (0, 0));
    }

    #[test]
    fn below_rate_does_not_open() {
        let t = Instant::now();
        let b = Breaker::new_at(cfg(), t);
        // 3 ok + 1 fail = 25% < 50% even though volume is reached
        for _ in 0..3 {
            ok(&b, t);
        }
        assert_eq!(fail(&b, t), None);
        // 3 ok + 3 fail = 50%: opens
        ok(&b, t);
        assert_eq!(fail(&b, t), None); // 4 ok 2 fail = 33%
        assert_eq!(fail(&b, t), None); // 4/3 = 43%
        assert_eq!(fail(&b, t), Some(BreakerState::Open)); // 4/4 = 50%
    }

    #[test]
    fn burst_of_failures_inside_healthy_traffic_does_not_open() {
        let t = Instant::now();
        let b = Breaker::new_at(
            BreakerConfig {
                min_requests: 20,
                ..cfg()
            },
            t,
        );
        for _ in 0..30 {
            ok(&b, t);
        }
        // 5 consecutive failures (the old threshold) are 14% of 35.
        for _ in 0..5 {
            assert_eq!(fail(&b, t), None);
        }
        assert_eq!(b.state(t), BreakerState::Closed);
    }

    #[test]
    fn low_volume_does_not_open_even_at_100_percent_failures() {
        let t = Instant::now();
        let b = Breaker::new_at(
            BreakerConfig {
                min_requests: 20,
                ..cfg()
            },
            t,
        );
        for _ in 0..19 {
            assert_eq!(fail(&b, t), None);
        }
        assert_eq!(fail(&b, t), Some(BreakerState::Open));
    }

    #[test]
    fn old_outcomes_roll_out_of_the_window() {
        let t0 = Instant::now();
        let b = Breaker::new_at(cfg(), t0);
        for _ in 0..3 {
            fail(&b, t0);
        }
        // 11 s later those failures are outside the 10 s window, so a fourth
        // failure sees only itself (1 sample < min_requests).
        let t1 = t0 + Duration::from_secs(11);
        assert_eq!(b.window(t1), (0, 0));
        assert_eq!(fail(&b, t1), None);
        assert_eq!(b.window(t1), (0, 1));
        assert_eq!(b.state(t1), BreakerState::Closed);
    }

    #[test]
    fn window_is_rolling_not_fixed() {
        let t0 = Instant::now();
        let b = Breaker::new_at(cfg(), t0);
        fail(&b, t0);
        fail(&b, t0 + Duration::from_secs(4));
        fail(&b, t0 + Duration::from_secs(8));
        // at t=9.5 s all three are still inside the window: the 4th opens it
        assert_eq!(
            fail(&b, t0 + Duration::from_millis(9500)),
            Some(BreakerState::Open)
        );
    }

    #[test]
    fn failed_probe_reopens() {
        let t0 = Instant::now();
        let b = Breaker::new_at(cfg(), t0);
        for _ in 0..4 {
            fail(&b, t0);
        }
        let t1 = t0 + Duration::from_millis(1500);
        let (p, _) = b.acquire(t1);
        assert_eq!(p, Permit::Probe);
        assert_eq!(b.on_failure(p, t1), Some(BreakerState::Open));
        assert_eq!(b.acquire(t1).0, Permit::Denied);
        assert_eq!(b.acquire(t1 + Duration::from_millis(1001)).0, Permit::Probe);
    }

    #[test]
    fn released_probe_frees_the_slot() {
        let t0 = Instant::now();
        let b = Breaker::new_at(cfg(), t0);
        for _ in 0..4 {
            fail(&b, t0);
        }
        let t1 = t0 + Duration::from_millis(1500);
        let (p, _) = b.acquire(t1);
        assert_eq!(b.acquire(t1).0, Permit::Denied);
        b.release(p);
        assert_eq!(b.acquire(t1).0, Permit::Probe);
    }

    #[test]
    fn panic_permit_success_closes_failure_keeps_open_period() {
        let t0 = Instant::now();
        let b = Breaker::new_at(cfg(), t0);
        for _ in 0..4 {
            fail(&b, t0);
        }
        assert_eq!(b.opened_at(), Some(t0));
        // failed panic request: still open, opened_at unchanged
        let t1 = t0 + Duration::from_millis(100);
        assert_eq!(b.on_failure(Permit::Panic, t1), None);
        assert_eq!(b.opened_at(), Some(t0));
        assert_eq!(b.state(t1), BreakerState::Open);
        // successful panic request closes it
        assert_eq!(b.on_success(Permit::Panic, t1), Some(BreakerState::Closed));
        assert_eq!(b.state(t1), BreakerState::Closed);
        assert_eq!(b.acquire(t1).0, Permit::Allowed);
    }

    #[test]
    fn late_success_while_open_does_not_close() {
        // a request admitted while closed can finish after the breaker opened
        let t0 = Instant::now();
        let b = Breaker::new_at(cfg(), t0);
        for _ in 0..4 {
            fail(&b, t0);
        }
        assert_eq!(b.on_success(Permit::Allowed, t0), None);
        assert_eq!(b.state(t0), BreakerState::Open);
    }
}
