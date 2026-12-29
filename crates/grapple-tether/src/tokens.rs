//! The current tokens and their refresh (contract section 2, "Token lifetime and refresh").
//!
//! One lock around everything: two refreshes with the same refresh token would make tether see a
//! reused token and revoke the sign-in, so they must never race. For the same reason a refreshed pair
//! is kept even when the store cannot take it right now (a locked keyring): the old one is used up. It
//! stays in memory and is saved as soon as the store works again.

use crate::config::TetherConfig;
use crate::error::{Error, Result};
use crate::oauth::{self, TokenResponse};
use crate::secret::Secret;
use crate::store::{StoredTokens, TokenStore};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// Refresh when the access token has less than this left (seconds).
pub const REFRESH_MARGIN_SECS: i64 = 24 * 3600;

/// The first wait before a pair the store refused is saved again (doubling up to the second).
const SAVE_AGAIN: Duration = Duration::from_secs(1);
const SAVE_AGAIN_MAX: Duration = Duration::from_secs(300);

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Default)]
struct Cache {
    /// `None` until loaded; `Some(None)` = loaded, nothing stored.
    tokens: Option<Option<StoredTokens>>,
    /// The store refused `tokens`; a task is trying again.
    retrying: bool,
}

#[derive(Clone)]
pub struct TokenManager {
    config: TetherConfig,
    http: reqwest::Client,
    store: Arc<dyn TokenStore>,
    cache: Arc<Mutex<Cache>>,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Keyring(e.to_string()))?
}

fn stored(response: TokenResponse) -> StoredTokens {
    StoredTokens {
        access_token: response.access_token,
        refresh_token: response.refresh_token,
        expires_at: now_secs() + response.expires_in.max(0),
        scopes: response.scope.split(' ').filter(|s| !s.is_empty()).map(String::from).collect(),
    }
}

impl TokenManager {
    pub fn new(config: TetherConfig, http: reqwest::Client, store: Arc<dyn TokenStore>) -> Self {
        TokenManager {
            config,
            http,
            store,
            cache: Arc::default(),
        }
    }

    async fn loaded<'a>(&self, guard: &'a mut OwnedMutexGuard<Cache>) -> Result<&'a mut Option<StoredTokens>> {
        if guard.tokens.is_none() {
            let store = self.store.clone();
            let tokens = blocking(move || store.load()).await?;
            guard.tokens = Some(tokens);
        }
        Ok(guard.tokens.as_mut().expect("just loaded"))
    }

    pub async fn is_signed_in(&self) -> Result<bool> {
        let mut guard = self.cache.clone().lock_owned().await;
        Ok(self.loaded(&mut guard).await?.is_some())
    }

    /// What the stored sign-in was granted (empty when signed out).
    pub async fn scopes(&self) -> Result<Vec<String>> {
        let mut guard = self.cache.clone().lock_owned().await;
        Ok(self.loaded(&mut guard).await?.as_ref().map(|t| t.scopes.clone()).unwrap_or_default())
    }

    /// Keep the pair of a new sign-in; returns the pair it replaced, if any. If it cannot be saved, nothing
    /// changes (the person is there to see the error, and the caller drops the new sign-in).
    pub async fn set(&self, response: TokenResponse) -> Result<Option<StoredTokens>> {
        let mut guard = self.cache.clone().lock_owned().await;
        let previous = self.loaded(&mut guard).await?.clone();
        let tokens = stored(response);
        let (store, copy) = (self.store.clone(), tokens.clone());
        blocking(move || store.save(&copy)).await?;
        guard.tokens = Some(Some(tokens));
        Ok(previous)
    }

    /// Keep a refreshed pair, whether or not the store takes it.
    async fn keep_locked(&self, guard: &mut OwnedMutexGuard<Cache>, response: TokenResponse) {
        let tokens = stored(response);
        let (store, copy) = (self.store.clone(), tokens.clone());
        guard.tokens = Some(Some(tokens));
        if let Err(err) = blocking(move || store.save(&copy)).await {
            tracing::warn!(error = %err, "the refreshed tether sign-in is not saved yet");
            if !std::mem::replace(&mut guard.retrying, true) {
                self.save_later();
            }
        }
    }

    /// Try to save the current pair again until it works, it was forgotten, or this manager is gone.
    fn save_later(&self) {
        let (store, cache) = (self.store.clone(), Arc::downgrade(&self.cache));
        tokio::spawn(async move {
            let mut wait = SAVE_AGAIN;
            loop {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(SAVE_AGAIN_MAX);
                let Some(cache) = cache.upgrade() else { return };
                // Held while saving, so a sign-out can never be undone by a late save.
                let mut guard = cache.lock().await;
                let saved = match guard.tokens.clone().flatten() {
                    Some(tokens) => {
                        let store = store.clone();
                        blocking(move || store.save(&tokens)).await.is_ok()
                    }
                    None => true,
                };
                if saved {
                    guard.retrying = false;
                    return;
                }
            }
        });
    }

    async fn forget_locked(&self, guard: &mut OwnedMutexGuard<Cache>) -> Result<()> {
        guard.tokens = Some(None);
        let store = self.store.clone();
        blocking(move || store.clear()).await
    }

    /// In a task of its own: once tether has the old token the answer must be kept, even when whoever asked has
    /// stopped waiting for it.
    async fn refresh_locked(&self, mut guard: OwnedMutexGuard<Cache>) -> Result<Secret> {
        let me = self.clone();
        tokio::spawn(async move { me.refresh_now(&mut guard).await }).await.map_err(|e| Error::Keyring(e.to_string()))?
    }

    async fn refresh_now(&self, guard: &mut OwnedMutexGuard<Cache>) -> Result<Secret> {
        let current = self
            .loaded(guard)
            .await?
            .clone()
            .ok_or(Error::NotSignedIn)?;
        match oauth::refresh(&self.http, &self.config, &current.refresh_token).await {
            Ok(response) => {
                let access = response.access_token.clone();
                self.keep_locked(guard, response).await;
                Ok(access)
            }
            Err(Error::OAuth { error, .. }) if error == "invalid_grant" => {
                self.forget_locked(guard).await?;
                Err(Error::SignedOut)
            }
            Err(err) => Err(err),
        }
    }

    /// A usable access token, refreshed first if it is close to running out. A failed refresh
    /// (network) still returns the old token while it has not run out.
    pub async fn access_token(&self) -> Result<Secret> {
        let mut guard = self.cache.clone().lock_owned().await;
        let current = self
            .loaded(&mut guard)
            .await?
            .clone()
            .ok_or(Error::NotSignedIn)?;
        if current.expires_at - now_secs() > REFRESH_MARGIN_SECS {
            return Ok(current.access_token);
        }
        match self.refresh_locked(guard).await {
            Ok(token) => Ok(token),
            Err(Error::SignedOut) => Err(Error::SignedOut),
            Err(_) if current.expires_at > now_secs() => Ok(current.access_token),
            Err(err) => Err(err),
        }
    }

    /// Refresh now, because tether refused the access token (401, gateway 4004). `rejected` is the
    /// token that was refused: if another task refreshed meanwhile, its newer token is returned
    /// instead of refreshing again.
    pub async fn refresh_after_rejection(&self, rejected: &Secret) -> Result<Secret> {
        let mut guard = self.cache.clone().lock_owned().await;
        let current = self
            .loaded(&mut guard)
            .await?
            .clone()
            .ok_or(Error::SignedOut)?;
        if &current.access_token != rejected {
            return Ok(current.access_token);
        }
        self.refresh_locked(guard).await
    }

    /// Forget the tokens here (after a revoke, or when tether says the sign-in is gone).
    pub async fn forget(&self) -> Result<()> {
        let mut guard = self.cache.clone().lock_owned().await;
        self.forget_locked(&mut guard).await
    }

    /// Sign out at tether, then forget. Returns whether tether confirmed it; the local tokens are
    /// gone either way.
    pub async fn sign_out(&self) -> Result<bool> {
        let mut guard = self.cache.clone().lock_owned().await;
        let current = self.loaded(&mut guard).await?.clone();
        let revoked = match &current {
            Some(t) => oauth::revoke(&self.http, &self.config, &t.refresh_token)
                .await
                .is_ok(),
            None => true,
        };
        self.forget_locked(&mut guard).await?;
        Ok(revoked)
    }
}
