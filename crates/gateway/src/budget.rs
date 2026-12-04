//! Monthly USD budgets: checked before the call with an estimate (reserved),
//! settled afterwards with the actual cost.

use crate::error::GatewayError;
use crate::keys::VirtualKey;
use crate::store::Store;
use chrono::{Datelike, TimeZone, Utc};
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

/// `year * 12 + month0` for the UTC month containing `ms`.
pub fn month_id(ms: i64) -> i32 {
    let d = Utc.timestamp_millis_opt(ms).single().unwrap_or_default();
    d.year() * 12 + d.month0() as i32
}

/// Unix ms of the first instant of the UTC month containing `ms`.
pub fn month_start_ms(ms: i64) -> i64 {
    let d = Utc.timestamp_millis_opt(ms).single().unwrap_or_default();
    Utc.with_ymd_and_hms(d.year(), d.month(), 1, 0, 0, 0)
        .single()
        .map(|t| t.timestamp_millis())
        .unwrap_or(0)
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
        // 2026-12-04T00:00:00Z
        let ms = 1_796_342_400_000;
        let start = month_start_ms(ms);
        assert!(start <= ms && ms - start < 31 * 86_400_000);
        assert_eq!(month_id(start), month_id(ms));
        assert_ne!(month_id(start - 1), month_id(ms));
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

    #[tokio::test]
    async fn no_budget_is_unlimited() {
        let b = Budgets::new(Store::open("sqlite::memory:").await.unwrap());
        assert!(b.reserve(&key(None), 1e9, 0).await.is_ok());
    }
}
