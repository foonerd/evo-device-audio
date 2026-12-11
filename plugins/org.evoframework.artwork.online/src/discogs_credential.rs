// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The Discogs token for the artist-artwork cascade.
//!
//! The token is the operator's Discogs Personal Access Token. It is owned by
//! `org.evoframework.metadata.online`, which is where the operator enters it,
//! and this plugin reads it through the framework's provider-credential grant
//! rather than holding a second copy. A change to it is published to the
//! owner's credential channel and not to this plugin's, so nothing here hears
//! of one.
//!
//! So nothing is kept. Each artist-artwork resolve reads the grant and builds
//! a client for that resolve alone: a token with a value is the client for
//! that resolve; an absent, empty or non-text token, or a read that fails,
//! means Discogs is not called for it. The next resolve reads again, so a
//! token stored, replaced or removed is seen by the next resolve without a
//! reload. Every client shares the one rate limiter made at load.

use std::sync::Arc;

use evo_online_providers::{discogs::DiscogsClient, rate_limit::RateLimiter};
use evo_plugin_sdk::contract::context::CredentialVaultHandle;

use crate::{ArtworkOnlinePlugin, PLUGIN_NAME};

/// Provider id this plugin names when asking the framework for
/// the Discogs credential.
///
/// Deliberately a PROVIDER id, not a vault key: the token lives
/// in `org.evoframework.metadata.online`'s scope and this plugin
/// cannot address that scope directly. It names the provider and
/// the framework's registry decides — see
/// `CredentialVaultHandle::fetch_for_provider`.
pub(crate) const DISCOGS_PROVIDER_ID: &str = "discogs";

/// Logged when the grant cannot be read. It says what happens to this
/// resolve and that the next one reads again; it does not say the source is
/// disabled, because nothing is.
const GRANT_READ_FAILED: &str = "provider-credential read failed; Discogs is \
     not called for this resolve, and the next resolve reads the grant again";

/// What the grant held when asked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DiscogsToken {
    /// A token with a value.
    Present(String),
    /// No token, an empty one, a refused grant, an unknown provider, or a
    /// value that is not text.
    Absent,
    /// The read failed.
    Unreadable,
}

/// Read the Discogs token through the provider-credential grant.
///
/// A refused grant, an absent token and an unknown provider are
/// indistinguishable by design, and all three read as [`DiscogsToken::Absent`].
pub(crate) async fn read_discogs_token(
    vault: &Arc<dyn CredentialVaultHandle>,
) -> DiscogsToken {
    match vault
        .fetch_for_provider(DISCOGS_PROVIDER_ID.to_string())
        .await
    {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(s) if !s.trim().is_empty() => DiscogsToken::Present(s),
            Ok(_) => DiscogsToken::Absent,
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    provider_id = DISCOGS_PROVIDER_ID,
                    error = %e,
                    "provider credential is not valid UTF-8; Discogs is \
                     not called for this resolve"
                );
                DiscogsToken::Absent
            }
        },
        Ok(None) => DiscogsToken::Absent,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                provider_id = DISCOGS_PROVIDER_ID,
                error = %e,
                "{GRANT_READ_FAILED}"
            );
            DiscogsToken::Unreadable
        }
    }
}

/// What a resolve needs to build its Discogs client: the vault handle, the
/// plugin's HTTP client, the one rate limiter made at load, and the
/// user-agent. Holds no token.
pub(crate) struct DiscogsSource {
    vault: Arc<dyn CredentialVaultHandle>,
    http: reqwest::Client,
    rate: Arc<RateLimiter>,
    user_agent: String,
}

impl DiscogsSource {
    pub(crate) fn new(
        vault: Arc<dyn CredentialVaultHandle>,
        http: reqwest::Client,
        rate: Arc<RateLimiter>,
        user_agent: String,
    ) -> Self {
        Self {
            vault,
            http,
            rate,
            user_agent,
        }
    }

    /// The Discogs client for one resolve, from the token the grant holds
    /// now. `None` when there is no usable token or the read failed.
    pub(crate) async fn client_for_resolve(
        &self,
    ) -> Option<Arc<DiscogsClient>> {
        match read_discogs_token(&self.vault).await {
            DiscogsToken::Present(token) => DiscogsClient::new(
                self.http.clone(),
                Arc::clone(&self.rate),
                self.user_agent.clone(),
                token,
            )
            .map(Arc::new),
            DiscogsToken::Absent | DiscogsToken::Unreadable => None,
        }
    }
}

impl ArtworkOnlinePlugin {
    /// The Discogs client for the artist-artwork resolve being set up, or
    /// `None` when Discogs is not to be called for it.
    pub(crate) async fn discogs_for_resolve(
        &self,
    ) -> Option<Arc<DiscogsClient>> {
        match self.discogs_source.as_ref() {
            Some(source) => source.client_for_resolve().await,
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evo_plugin_sdk::contract::context::{
        CredentialChangeEvent, CredentialFetchFuture, CredentialListingsFuture,
        CredentialMetadata, CredentialMutateFuture, CredentialRequestFuture,
        CredentialVaultError,
    };
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::broadcast;

    /// A vault whose provider grant holds what a test puts in it, and which
    /// records what it was asked for.
    struct FakeVault {
        grant: Mutex<Result<Option<Vec<u8>>, CredentialVaultError>>,
        providers_asked: Mutex<Vec<String>>,
        own_scope_asked: Mutex<Vec<String>>,
    }

    impl FakeVault {
        fn holding(token: Option<&str>) -> Arc<Self> {
            Arc::new(Self {
                grant: Mutex::new(Ok(token.map(|t| t.as_bytes().to_vec()))),
                providers_asked: Mutex::new(Vec::new()),
                own_scope_asked: Mutex::new(Vec::new()),
            })
        }
        fn set(&self, grant: Result<Option<Vec<u8>>, CredentialVaultError>) {
            *self.grant.lock().unwrap() = grant;
        }
        fn set_token(&self, token: Option<&str>) {
            self.set(Ok(token.map(|t| t.as_bytes().to_vec())));
        }
        fn providers_asked(&self) -> Vec<String> {
            self.providers_asked.lock().unwrap().clone()
        }
    }

    impl CredentialVaultHandle for FakeVault {
        fn fetch(&self, key: String) -> CredentialFetchFuture<'_> {
            self.own_scope_asked.lock().unwrap().push(key);
            Box::pin(async { Ok(None) })
        }
        fn fetch_for_provider(
            &self,
            provider_id: String,
        ) -> CredentialFetchFuture<'_> {
            self.providers_asked.lock().unwrap().push(provider_id);
            let grant = self.grant.lock().unwrap().clone();
            Box::pin(async move { grant })
        }
        fn store(
            &self,
            _key: String,
            _value: Vec<u8>,
            _metadata: CredentialMetadata,
        ) -> CredentialMutateFuture<'_> {
            Box::pin(async { Ok(()) })
        }
        fn delete(&self, _key: String) -> CredentialMutateFuture<'_> {
            Box::pin(async { Ok(()) })
        }
        fn list_keys(&self) -> CredentialListingsFuture<'_> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn request_from_operator(
            &self,
            _key: String,
            _prompt_text: String,
            _metadata: CredentialMetadata,
        ) -> CredentialRequestFuture<'_> {
            Box::pin(async {
                Err(CredentialVaultError::PromptDeclined("test".into()))
            })
        }
        fn subscribe_changes(
            &self,
        ) -> broadcast::Receiver<CredentialChangeEvent> {
            broadcast::channel(1).1
        }
    }

    /// A source over `vault`, with the limiter returned so a test can count
    /// who holds it.
    fn source_over(
        vault: &Arc<FakeVault>,
    ) -> (DiscogsSource, Arc<RateLimiter>) {
        let rate = Arc::new(RateLimiter::new(Duration::from_millis(1)));
        let dynvault: Arc<dyn CredentialVaultHandle> = vault.clone();
        (
            DiscogsSource::new(
                dynvault,
                reqwest::Client::builder().build().unwrap(),
                Arc::clone(&rate),
                "evo/1.0 test".to_string(),
            ),
            rate,
        )
    }

    #[tokio::test]
    async fn a_token_with_a_value_is_the_client_for_that_resolve() {
        let vault = FakeVault::holding(Some("TOKEN"));
        let (source, _rate) = source_over(&vault);
        assert!(source.client_for_resolve().await.is_some());
        assert_eq!(
            vault.providers_asked(),
            vec![DISCOGS_PROVIDER_ID.to_string()],
            "the grant is read by provider id"
        );
        assert!(
            vault.own_scope_asked.lock().unwrap().is_empty(),
            "the plugin's own scope is not asked for the token"
        );
    }

    #[tokio::test]
    async fn an_absent_empty_or_non_text_token_means_discogs_is_not_called() {
        for held in [None, Some(""), Some("   "), Some("\n")] {
            let vault = FakeVault::holding(held);
            let (source, _rate) = source_over(&vault);
            assert!(
                source.client_for_resolve().await.is_none(),
                "no client for {held:?}"
            );
        }
        let vault = FakeVault::holding(None);
        vault.set(Ok(Some(vec![0xff, 0xfe])));
        let (source, _rate) = source_over(&vault);
        assert!(
            source.client_for_resolve().await.is_none(),
            "no client for a value that is not text"
        );
    }

    #[tokio::test]
    async fn a_failed_read_skips_this_resolve_and_the_next_reads_again() {
        let vault = FakeVault::holding(Some("TOKEN"));
        vault.set(Err(CredentialVaultError::Persistence("busy".into())));
        let (source, _rate) = source_over(&vault);
        assert!(
            source.client_for_resolve().await.is_none(),
            "a failed read does not call Discogs"
        );

        // The vault recovers; nothing was remembered from the failure.
        vault.set_token(Some("TOKEN"));
        assert!(source.client_for_resolve().await.is_some());
        assert_eq!(
            vault.providers_asked().len(),
            2,
            "each resolve reads the grant"
        );
    }

    #[tokio::test]
    async fn a_token_that_changes_between_resolves_is_seen_without_a_reload() {
        let vault = FakeVault::holding(None);
        let (source, _rate) = source_over(&vault);

        // No token yet: not called.
        assert!(source.client_for_resolve().await.is_none());

        // The operator stores one in metadata; the next resolve has it.
        vault.set_token(Some("FIRST"));
        let first = source.client_for_resolve().await.expect("first token");

        // The operator replaces it; the next resolve builds a new client.
        vault.set_token(Some("SECOND"));
        let second = source.client_for_resolve().await.expect("second token");
        assert!(
            !Arc::ptr_eq(&first, &second),
            "a replaced token is a new client, not the first one kept"
        );

        // The operator removes it; the next resolve is without Discogs.
        vault.set_token(None);
        assert!(source.client_for_resolve().await.is_none());
        assert_eq!(vault.providers_asked().len(), 4);
    }

    #[tokio::test]
    async fn every_client_shares_the_one_rate_limiter_made_at_load() {
        let vault = FakeVault::holding(Some("TOKEN"));
        let (source, rate) = source_over(&vault);
        assert_eq!(Arc::strong_count(&rate), 2, "the test's and the source's");

        let first = source.client_for_resolve().await.unwrap();
        let second = source.client_for_resolve().await.unwrap();
        assert_eq!(
            Arc::strong_count(&rate),
            4,
            "both clients hold the limiter made at load, and neither made \
             its own"
        );
        drop((first, second));
        assert_eq!(Arc::strong_count(&rate), 2, "nothing keeps a client");
    }

    #[tokio::test]
    async fn no_client_or_token_is_kept_from_one_resolve_to_the_next() {
        let vault = FakeVault::holding(Some("TOKEN"));
        let (source, rate) = source_over(&vault);
        let before = Arc::strong_count(&rate);
        for _ in 0..3 {
            let _ = source.client_for_resolve().await;
        }
        assert_eq!(
            Arc::strong_count(&rate),
            before,
            "no client outlives its resolve"
        );
    }

    #[tokio::test]
    async fn the_plugin_reads_the_grant_on_each_resolve_and_not_before_load() {
        use evo_plugin_sdk::contract::Plugin;

        let mut plugin = ArtworkOnlinePlugin::new();
        assert!(
            plugin.discogs_for_resolve().await.is_none(),
            "no source before load, no Discogs"
        );

        let vault = FakeVault::holding(Some("TOKEN"));
        let (source, _rate) = source_over(&vault);
        plugin.discogs_source = Some(source);
        assert!(plugin.discogs_for_resolve().await.is_some());
        vault.set_token(None);
        assert!(plugin.discogs_for_resolve().await.is_none());

        // Unload takes the source away: no read afterwards.
        vault.set_token(Some("TOKEN"));
        let asked = vault.providers_asked().len();
        plugin.unload().await.unwrap();
        assert!(plugin.discogs_for_resolve().await.is_none());
        assert_eq!(vault.providers_asked().len(), asked);
    }

    #[test]
    fn the_failed_read_warning_does_not_claim_the_source_is_disabled() {
        assert!(GRANT_READ_FAILED.contains("read failed"));
        assert!(GRANT_READ_FAILED.contains("not called for this resolve"));
        assert!(
            GRANT_READ_FAILED.contains("next resolve reads the grant again")
        );
        assert!(
            !GRANT_READ_FAILED.contains("disabled"),
            "a failed read does not disable the source"
        );
    }
}
