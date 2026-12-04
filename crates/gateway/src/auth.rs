//! Virtual key generation, lookup and admin-token checks.

use crate::error::GatewayError;
use crate::keys::VirtualKey;
use crate::store::{NewKey, Store};
use axum::http::{header, HeaderMap};
use dashmap::DashMap;
use rand::distributions::Alphanumeric;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub fn hash_key(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

pub fn generate_secret() -> String {
    let body: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(40)
        .map(char::from)
        .collect();
    format!("sk-gw-{body}")
}

pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Constant-time comparison to avoid leaking the admin token via timing.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

#[derive(Clone)]
pub struct KeyCache {
    by_hash: Arc<DashMap<String, Arc<VirtualKey>>>,
    store: Store,
}

impl KeyCache {
    pub async fn load(store: Store) -> Result<Self, GatewayError> {
        let c = Self {
            by_hash: Arc::new(DashMap::new()),
            store,
        };
        c.refresh().await?;
        Ok(c)
    }

    /// Reload from the database (picks up changes made by other instances).
    pub async fn refresh(&self) -> Result<(), GatewayError> {
        let keys = self.store.active_keys().await?;
        let live: std::collections::HashSet<String> = keys.iter().map(|(h, _)| h.clone()).collect();
        for (h, k) in keys {
            self.by_hash.insert(h, Arc::new(k));
        }
        self.by_hash.retain(|h, _| live.contains(h));
        Ok(())
    }

    pub fn authenticate(&self, headers: &HeaderMap) -> Result<Arc<VirtualKey>, GatewayError> {
        let token = bearer(headers).ok_or(GatewayError::Unauthorized)?;
        self.by_hash
            .get(&hash_key(token))
            .map(|k| k.clone())
            .ok_or(GatewayError::Unauthorized)
    }

    /// Create a key; returns the key and its plaintext secret (shown once).
    pub async fn create(
        &self,
        mut key: VirtualKey,
    ) -> Result<(Arc<VirtualKey>, String), GatewayError> {
        let secret = generate_secret();
        let hash = hash_key(&secret);
        key.id = uuid::Uuid::new_v4().to_string();
        let prefix = &secret[..10];
        self.store
            .insert_key(NewKey {
                key: &key,
                key_hash: &hash,
                key_prefix: prefix,
            })
            .await?;
        let key = Arc::new(key);
        self.by_hash.insert(hash, key.clone());
        Ok((key, secret))
    }

    pub async fn revoke(&self, id: &str, now_ms: i64) -> Result<bool, GatewayError> {
        let ok = self.store.revoke_key(id, now_ms).await?;
        if ok {
            self.by_hash.retain(|_, k| k.id != id);
        }
        Ok(ok)
    }

    pub fn list(&self) -> Vec<Arc<VirtualKey>> {
        let mut v: Vec<_> = self.by_hash.iter().map(|e| e.value().clone()).collect();
        v.sort_by_key(|k| k.created_at);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::InjectionMode;
    use axum::http::HeaderValue;

    #[test]
    fn bearer_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc"),
        );
        assert_eq!(bearer(&h), Some("abc"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(bearer(&h), None);
    }

    #[test]
    fn constant_time_eq() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
    }

    #[tokio::test]
    async fn create_authenticate_revoke() {
        let store = Store::open("sqlite::memory:").await.unwrap();
        let cache = KeyCache::load(store).await.unwrap();
        let (k, secret) = cache
            .create(VirtualKey {
                id: String::new(),
                name: "t".into(),
                team: Some("x".into()),
                allowed_models: vec![],
                rpm: Some(5),
                tpm: None,
                monthly_budget_usd: None,
                max_tokens: None,
                semantic_cache: false,
                redact_upstream: false,
                injection_mode: InjectionMode::Off,
                created_at: 1,
            })
            .await
            .unwrap();
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {secret}")).unwrap(),
        );
        assert_eq!(cache.authenticate(&h).unwrap().id, k.id);
        // survives a reload from the database
        cache.refresh().await.unwrap();
        assert!(cache.authenticate(&h).is_ok());
        assert!(cache.revoke(&k.id, 2).await.unwrap());
        assert!(matches!(
            cache.authenticate(&h),
            Err(GatewayError::Unauthorized)
        ));
        assert!(!cache.revoke(&k.id, 3).await.unwrap());
    }
}
