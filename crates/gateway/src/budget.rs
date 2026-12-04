//! Monthly USD budgets: checked before the call with an estimate (reserved),
//! settled afterwards with the actual cost.

use crate::error::GatewayError;
use crate::keys::VirtualKey;
use crate::store::Store;
use crate::timeutil::{month_id, month_start_ms};
use dashmap::DashMap;
use parking_lot::Mutex;
use std::sync::Arc;

#[derive(Debug, Default)]
struct State {
    month: i32,
    spent: f64,
    reserved: f64,
    loaded: bool,
}

#[derive(Clone)]
pub struct Budgets {
    store: Store,
    states: Arc<DashMap<String, Arc<Mutex<State>>>>,
}

/// Held between `reserve` and `settle`.
#[derive(Debug, Clone, Copy)]
pub struct Reservation {
    pub amount: f64,
    tracked: bool,
}

impl Budgets {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            states: Arc::new(DashMap::new()),
        }
    }

    fn state(&self, id: &str) -> Arc<Mutex<State>> {
        self.states.entry(id.to_string()).or_default().clone()
    }

    async fn ensure_current(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<Arc<Mutex<State>>, GatewayError> {
        let st = self.state(id);
        let need_load = {
            let mut g = st.lock();
            let m = month_id(now_ms);
            if g.month != m {
                g.month = m;
                g.spent = 0.0;
                g.loaded = false;
            }
            !g.loaded
        };
        if need_load {
            let spent = self.store.spent_since(id, month_start_ms(now_ms)).await?;
            let mut g = st.lock();
            if !g.loaded {
                g.spent = spent;
                g.loaded = true;
            }
        }
        Ok(st)
    }

    pub async fn reserve(
        &self,
        key: &VirtualKey,
        estimate_usd: f64,
        now_ms: i64,
    ) -> Result<Reservation, GatewayError> {
        let Some(limit) = key.monthly_budget_usd else {
            return Ok(Reservation {
                amount: 0.0,
                tracked: false,
            });
        };
        let st = self.ensure_current(&key.id, now_ms).await?;
        let mut g = st.lock();
        if g.spent >= limit || g.spent + g.reserved + estimate_usd > limit {
            return Err(GatewayError::BudgetExceeded);
        }
        g.reserved += estimate_usd;
        Ok(Reservation {
            amount: estimate_usd,
            tracked: true,
        })
    }

    pub fn settle(&self, key_id: &str, r: Reservation, actual_usd: f64) {
        if !r.tracked {
            return;
        }
        let st = self.state(key_id);
        let mut g = st.lock();
        g.reserved = (g.reserved - r.amount).max(0.0);
        g.spent += actual_usd;
    }

    pub async fn spent(&self, key_id: &str, now_ms: i64) -> f64 {
        match self.ensure_current(key_id, now_ms).await {
            Ok(st) => st.lock().spent,
            Err(_) => 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::InjectionMode;

    fn key(budget: Option<f64>) -> VirtualKey {
        VirtualKey {
            id: "k".into(),
            name: "k".into(),
            team: None,
            allowed_models: vec![],
            rpm: None,
            tpm: None,
            monthly_budget_usd: budget,
            max_tokens: None,
            semantic_cache: false,
            redact_upstream: false,
            injection_mode: InjectionMode::Off,
            created_at: 0,
        }
    }

    #[test]
    fn month_math() {
        let ms = 1_796_342_400_000;
        let start = month_start_ms(ms);
        assert!(start <= ms && ms - start < 31 * 86_400_000);
        assert_eq!(month_id(start), month_id(ms));
    }

    #[tokio::test]
    async fn reserve_settle_and_exhaust() {
        let b = Budgets::new(Store::open("sqlite::memory:").await.unwrap());
        let k = key(Some(1.0));
        let now = 1_796_342_400_000;
        let r1 = b.reserve(&k, 0.4, now).await.unwrap();
        // 0.4 reserved + 0.7 > 1.0
        assert!(matches!(
            b.reserve(&k, 0.7, now).await,
            Err(GatewayError::BudgetExceeded)
        ));
        b.settle(&k.id, r1, 0.9);
        // spent 0.9; an estimate of 0.2 would exceed
        assert!(b.reserve(&k, 0.2, now).await.is_err());
        let r2 = b.reserve(&k, 0.05, now).await.unwrap();
        b.settle(&k.id, r2, 0.2);
        // spent 1.1 >= limit: blocked even for tiny estimates
        assert!(b.reserve(&k, 0.0, now).await.is_err());
    }

    async fn pending(b: &Budgets, id: &str) -> (f64, f64) {
        let st = b.state(id);
        let g = st.lock();
        (g.spent, g.reserved)
    }

    #[tokio::test]
    async fn reservation_holds_budget_until_settled() {
        let b = Budgets::new(Store::open("sqlite::memory:").await.unwrap());
        let k = key(Some(1.0));
        let now = 1_796_342_400_000;
        let r = b.reserve(&k, 0.75, now).await.unwrap();
        assert_eq!(r.amount, 0.75);
        assert_eq!(pending(&b, &k.id).await, (0.0, 0.75));
        // a second request that would not fit next to the reservation is refused
        assert!(b.reserve(&k, 0.5, now).await.is_err());
        // refused reservations leave no trace
        assert_eq!(pending(&b, &k.id).await, (0.0, 0.75));
    }

    #[tokio::test]
    async fn settle_refunds_the_difference() {
        let b = Budgets::new(Store::open("sqlite::memory:").await.unwrap());
        let k = key(Some(1.0));
        let now = 1_796_342_400_000;
        let r = b.reserve(&k, 0.75, now).await.unwrap();
        // the call used only 0.125 of the 0.75 reserved
        b.settle(&k.id, r, 0.125);
        assert_eq!(pending(&b, &k.id).await, (0.125, 0.0));
        // the refunded 0.625 is available again: 0.125 + 0.75 <= 1.0
        let r2 = b.reserve(&k, 0.75, now).await.unwrap();
        // a failed call is settled with 0 and refunds everything
        b.settle(&k.id, r2, 0.0);
        assert_eq!(pending(&b, &k.id).await, (0.125, 0.0));
        assert_eq!(b.spent(&k.id, now).await, 0.125);
    }

    #[tokio::test]
    async fn settle_with_actual_above_reservation_is_recorded() {
        // Without a max_tokens bound the output can exceed the reserved default;
        // the real cost is still charged.
        let b = Budgets::new(Store::open("sqlite::memory:").await.unwrap());
        let k = key(Some(1.0));
        let now = 1_796_342_400_000;
        let r = b.reserve(&k, 0.25, now).await.unwrap();
        b.settle(&k.id, r, 0.5);
        assert_eq!(pending(&b, &k.id).await, (0.5, 0.0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_reservations_never_exceed_the_limit() {
        let b = Budgets::new(Store::open("sqlite::memory:").await.unwrap());
        let k = Arc::new(key(Some(1.0)));
        let now = 1_796_342_400_000;
        let mut tasks = Vec::new();
        for _ in 0..200 {
            let (b, k) = (b.clone(), k.clone());
            tasks.push(tokio::spawn(async move {
                b.reserve(&k, 0.125, now).await.is_ok()
            }));
        }
        let mut ok = 0;
        for t in tasks {
            ok += usize::from(t.await.unwrap());
        }
        // 1.0 / 0.125 = exactly 8 fit, however the 200 tasks interleave
        assert_eq!(ok, 8);
        assert_eq!(pending(&b, &k.id).await, (0.0, 1.0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_reserve_settle_cycles_never_overspend() {
        // Each call reserves 0.25 and uses 0.125 (<= its reservation). Whatever the
        // interleaving, spent + reserved must never exceed the limit.
        let b = Budgets::new(Store::open("sqlite::memory:").await.unwrap());
        let k = Arc::new(key(Some(1.0)));
        let now = 1_796_342_400_000;
        let mut tasks = Vec::new();
        for _ in 0..64 {
            let (b, k) = (b.clone(), k.clone());
            tasks.push(tokio::spawn(async move {
                let mut done = 0;
                for _ in 0..20 {
                    if let Ok(r) = b.reserve(&k, 0.25, now).await {
                        let (spent, reserved) = pending(&b, &k.id).await;
                        assert!(spent + reserved <= 1.0 + 1e-9, "{spent} + {reserved}");
                        tokio::task::yield_now().await;
                        b.settle(&k.id, r, 0.125);
                        done += 1;
                    }
                    tokio::task::yield_now().await;
                }
                done
            }));
        }
        let mut done = 0;
        for t in tasks {
            done += t.await.unwrap();
        }
        let (spent, reserved) = pending(&b, &k.id).await;
        assert_eq!(reserved, 0.0);
        assert!(spent <= 1.0 + 1e-9, "spent {spent}");
        assert_eq!(spent, done as f64 * 0.125);
        assert!(done >= 1);
    }

    #[tokio::test]
    async fn no_budget_is_unlimited() {
        let b = Budgets::new(Store::open("sqlite::memory:").await.unwrap());
        assert!(b.reserve(&key(None), 1e9, 0).await.is_ok());
    }
}
