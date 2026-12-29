//! [`Tether`]: one tether instance and its sign-in.

use crate::api::Api;
use crate::config::TetherConfig;
use crate::error::{Error, Result};
use crate::gateway::{self, GatewayHandle, GatewayOptions};
use crate::model::TetherUser;
use crate::oauth::{self, Browser, Loopback, SIGN_IN_TIMEOUT};
use crate::secret::Secret;
use crate::store::{KeyringStore, TokenStore};
use crate::tokens::TokenManager;
use std::sync::Arc;
use std::time::Duration;

pub struct Tether {
    config: TetherConfig,
    http: reqwest::Client,
    tokens: Arc<TokenManager>,
    api: Arc<Api>,
    sign_in_timeout: Duration,
}

/// What the browser brought back, and what trading it for tokens takes.
struct Answer {
    code: Secret,
    redirect_uri: String,
    verifier: Secret,
}

impl Tether {
    /// With any token store ([`crate::MemoryStore`] in tests).
    pub fn new(config: TetherConfig, store: Arc<dyn TokenStore>) -> Result<Self> {
        // Fails harmlessly when a provider is already installed.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let http = reqwest::Client::builder()
            .user_agent(concat!("grapple/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            // Never follow a redirect with a token on it.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let tokens = Arc::new(TokenManager::new(config.clone(), http.clone(), store));
        let api = Arc::new(Api::new(config.clone(), http.clone(), tokens.clone()));
        Ok(Tether {
            config,
            http,
            tokens,
            api,
            sign_in_timeout: SIGN_IN_TIMEOUT,
        })
    }

    /// The app's way: tokens in the system keyring (Secret Service), service "grapple".
    pub fn with_keyring(config: TetherConfig) -> Result<Self> {
        let store = KeyringStore::new(&config)?;
        Tether::new(config, Arc::new(store))
    }

    /// How long [`Tether::sign_in`] waits for the browser (default 5 minutes).
    pub fn set_sign_in_timeout(&mut self, timeout: Duration) {
        self.sign_in_timeout = timeout;
    }

    pub fn config(&self) -> &TetherConfig {
        &self.config
    }

    pub fn api(&self) -> &Api {
        &self.api
    }

    pub async fn is_signed_in(&self) -> Result<bool> {
        self.tokens.is_signed_in().await
    }

    /// What the stored sign-in was granted (`identify`, `invites`, ...); empty when signed out.
    pub async fn scopes(&self) -> Result<Vec<String>> {
        self.tokens.scopes().await
    }

    /// "Sign in with tether": opens the browser at tether's authorize page and waits for the
    /// answer on `http://127.0.0.1:<free port>/callback`. On success the tokens are in the store.
    /// First checks that the store works and that this tether can sign apps in at all, so the browser never
    /// opens for nothing: [`Error::Keyring`], [`Error::AppsUnsupported`] or [`Error::Unreachable`] instead.
    /// Asks for `invites` only when this tether has game invites (an older one refuses the scope).
    /// Signing in again is also how a sign-in without `invites` allows them ("Allow invites").
    /// `None`: signed in, but tether has not said who it is yet (the first READY does).
    pub async fn sign_in(&self, browser: &dyn Browser) -> Result<Option<TetherUser>> {
        self.sign_in_or_cancel(browser, std::future::pending()).await
    }

    /// [`Tether::sign_in`], ended with [`Error::Cancelled`] when `cancel` completes. Then nothing is kept, here or
    /// at tether, and a sign-in from before stays. Let it run to its end: dropping it halfway can leave a
    /// sign-in behind.
    pub async fn sign_in_or_cancel(&self, browser: &dyn Browser, cancel: impl Future<Output = ()>) -> Result<Option<TetherUser>> {
        let mut cancel = std::pin::pin!(cancel);
        let answer = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            r = self.ask_in_browser(browser) => r?,
        };
        let new = oauth::exchange_code(&self.http, &self.config, &answer.code, &answer.redirect_uri, &answer.verifier).await?;
        let refresh = new.refresh_token.clone();
        // Asked before the tokens are kept: from there on it is a sign-in, whatever the network does.
        let kept = tokio::select! {
            biased;
            _ = &mut cancel => Err(Error::Cancelled),
            me = self.api.me_with(&new.access_token) => Ok(me),
        };
        let kept = match kept {
            Ok(me) => self.tokens.set(new).await.map(|old| (me, old)),
            Err(e) => Err(e),
        };
        // Signing in again replaces the old sign-in, and one that is not kept is of no use: tell tether to drop
        // it (best effort).
        let (unused, result) = match kept {
            Ok((me, old)) => (old.map(|o| o.refresh_token), Ok(me)),
            Err(e) => (Some(refresh), Err(e)),
        };
        if let Some(token) = unused {
            let _ = oauth::revoke(&self.http, &self.config, &token).await;
        }
        result
    }

    /// The part of a sign-in before anything exists at tether: the checks, and the person's answer.
    async fn ask_in_browser(&self, browser: &dyn Browser) -> Result<Answer> {
        self.tokens.is_signed_in().await?;
        let unreachable = || {
            let host = self.config.origin().split_once("://").map_or(self.config.origin(), |(_, h)| h);
            Error::Unreachable(host.to_string())
        };
        match crate::probe::probe(&self.http, &self.config).await {
            crate::probe::Probe::Ok => {}
            crate::probe::Probe::Unsupported => return Err(Error::AppsUnsupported),
            crate::probe::Probe::Unreachable => return Err(unreachable()),
        }
        let invites = self.api.invites_supported().await.map_err(|_| unreachable())?;
        let scopes = if invites { oauth::SCOPES } else { oauth::SCOPES_WITHOUT_INVITES };
        let loopback = Loopback::bind().await?;
        let redirect_uri = loopback.redirect_uri();
        let state = oauth::random_b64(32);
        let pkce = oauth::pkce();
        let url = oauth::authorize_url(
            &self.config,
            &redirect_uri,
            state.expose(),
            &pkce.challenge,
            scopes,
        );
        browser.open(&url)?;
        drop(url);
        let code = loopback.wait(&state, self.sign_in_timeout).await?;
        Ok(Answer { code, redirect_uri, verifier: pkce.verifier })
    }

    /// Start the gateway task (needs a sign-in; without one it reports `SignedOut` and stops).
    pub fn connect(&self) -> GatewayHandle {
        self.connect_with(GatewayOptions::default())
    }

    pub fn connect_with(&self, options: GatewayOptions) -> GatewayHandle {
        gateway::spawn(self.api.clone(), self.tokens.clone(), options)
    }

    /// Sign out: close the gateway (if given), revoke at tether, delete the tokens from the store.
    /// The tokens are deleted even when tether cannot be reached; then `Err` says the revoke did
    /// not happen (the sign-in stays listed in tether's Settings until it is signed out there).
    pub async fn sign_out(&self, gateway: Option<GatewayHandle>) -> Result<()> {
        if let Some(g) = gateway {
            g.shutdown().await;
        }
        if self.tokens.sign_out().await? {
            Ok(())
        } else {
            Err(Error::Gateway(
                "signed out here, but tether could not be told".into(),
            ))
        }
    }
}
