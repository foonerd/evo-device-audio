// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The fanart.tv client and the vault key it is built from.
//!
//! The client is built from the operator's `fanart_tv_personal_api_key`
//! when the plugin loads. When that key is stored, replaced or removed
//! afterwards, the framework publishes a credential-change event, and the
//! reactor here rebuilds the client in place from what the vault then
//! holds: a key with a value installs a client, an empty or removed key
//! clears it, and an event for any other key leaves it as it is. A removal
//! by hash names no key, so it too is settled by reading the vault. Nothing
//! restarts.

use std::sync::Arc;

use evo_online_providers::{fanart::FanartClient, rate_limit::RateLimiter};
use evo_plugin_sdk::contract::context::{
    CredentialChangeEvent, CredentialChangeKind, CredentialVaultHandle,
};
use tokio::sync::{broadcast, RwLock};

use crate::PLUGIN_NAME;

/// Vault key the operator's fanart.tv personal API key lives
/// under. The framework credential vault owns the storage; this
/// plugin fetches the value at load and again whenever the vault
/// says the key changed.
pub(crate) const FANART_VAULT_KEY: &str = "fanart_tv_personal_api_key";

/// The fanart.tv client the artist-artwork cascade reads at each
/// resolve. `None` while no usable key is stored.
pub(crate) type FanartSlot = Arc<RwLock<Option<Arc<FanartClient>>>>;

/// Logged when the vault cannot be read. It says only that the read failed:
/// at load there is no client and the source stays off, but on a change the
/// client already installed is left as it was, so the line must not say the
/// source is disabled.
const VAULT_READ_FAILED: &str = "credential vault read failed; the fanart.tv \
     key could not be read, so the client is left as it was";

/// Logged when the stored value is not text. The value cannot be a key, so
/// the client is cleared, and the line says so: it does not say the key is
/// absent or the source disabled.
const VALUE_NOT_TEXT: &str = "credential vault value is not text; the \
     fanart.tv client is cleared";

/// What the vault held under [`FANART_VAULT_KEY`] when asked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FanartKey {
    /// A key with a value.
    Present(String),
    /// No row, an empty value, a value that is not text, or no vault:
    /// there is no key to use.
    Absent,
    /// The vault could not be read. Says nothing about the key.
    Unreadable,
}

/// Read the fanart.tv key from the vault.
pub(crate) async fn fetch_fanart_key(
    vault: Option<&Arc<dyn CredentialVaultHandle>>,
) -> FanartKey {
    let Some(vault) = vault else {
        return FanartKey::Absent;
    };
    match vault.fetch(FANART_VAULT_KEY.to_string()).await {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(s) if !s.trim().is_empty() => FanartKey::Present(s),
            Ok(_) => FanartKey::Absent,
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    key = FANART_VAULT_KEY,
                    error = %e,
                    "{VALUE_NOT_TEXT}"
                );
                FanartKey::Absent
            }
        },
        Ok(None) => FanartKey::Absent,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                key = FANART_VAULT_KEY,
                error = %e,
                "{VAULT_READ_FAILED}"
            );
            FanartKey::Unreadable
        }
    }
}

/// Build a client for `key`, sharing the plugin's HTTP client and the
/// fanart.tv rate limiter, so a new key does not reset the pacing.
pub(crate) fn build_fanart_client(
    http: &reqwest::Client,
    rate: &Arc<RateLimiter>,
    user_agent: &str,
    key: String,
) -> Option<Arc<FanartClient>> {
    FanartClient::new(http.clone(), Arc::clone(rate), user_agent, key)
        .map(Arc::new)
}

/// Apply one credential-change event to the fanart.tv client.
///
/// An event does something in three cases. It names [`FANART_VAULT_KEY`]:
/// a delete clears the client, and a put re-reads the vault. Or it is a
/// delete that names no key at all: the framework sends that when the
/// credential was removed by its hash, so the raw key is not known and any
/// key in this plugin's scope may have been the one removed. The vault is
/// re-read, which settles it either way. In both re-reads a key with a
/// value installs a new client, an empty or non-text value clears it, and a
/// vault that cannot be read leaves the client as it was, since the read
/// says nothing about the key. Any other event leaves the client alone and
/// reads nothing.
pub(crate) async fn apply_credential_change(
    event: &CredentialChangeEvent,
    vault: &Arc<dyn CredentialVaultHandle>,
    slot: &FanartSlot,
    http: &reqwest::Client,
    rate: &Arc<RateLimiter>,
    user_agent: &str,
) {
    let names_key = event.changed_keys.iter().any(|k| k == FANART_VAULT_KEY);
    let removed_by_hash = event.kind == CredentialChangeKind::Delete
        && event.changed_keys.is_empty();
    if !names_key && !removed_by_hash {
        return;
    }
    let new_client = match event.kind {
        CredentialChangeKind::Delete if names_key => None,
        CredentialChangeKind::Put | CredentialChangeKind::Delete => {
            match fetch_fanart_key(Some(vault)).await {
                FanartKey::Present(key) => {
                    build_fanart_client(http, rate, user_agent, key)
                }
                FanartKey::Absent => None,
                FanartKey::Unreadable => return,
            }
        }
    };
    let wired = new_client.is_some();
    *slot.write().await = new_client;
    tracing::info!(
        plugin = PLUGIN_NAME,
        key = FANART_VAULT_KEY,
        kind = ?event.kind,
        fanart_wired = wired,
        "reactor: re-resolved fanart.tv client"
    );
}

/// Background task spawned at load. Applies each credential-change
/// event to the fanart.tv client until the framework's sender closes
/// or the plugin aborts it on unload. A lagged receiver never ends
/// the task: it re-reads the vault, since a dropped event may have
/// been the one that mattered.
pub(crate) async fn fanart_credential_reactor(
    mut rx: broadcast::Receiver<CredentialChangeEvent>,
    vault: Arc<dyn CredentialVaultHandle>,
    slot: FanartSlot,
    http: reqwest::Client,
    rate: Arc<RateLimiter>,
    user_agent: String,
) {
    loop {
        match rx.recv().await {
            Ok(event) => {
                apply_credential_change(
                    &event,
                    &vault,
                    &slot,
                    &http,
                    &rate,
                    &user_agent,
                )
                .await;
            }
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    missed,
                    "reactor: credential bus lagged; re-reading the \
                     fanart.tv key"
                );
                let put = CredentialChangeEvent {
                    changed_keys: vec![FANART_VAULT_KEY.to_string()],
                    kind: CredentialChangeKind::Put,
                };
                apply_credential_change(
                    &put,
                    &vault,
                    &slot,
                    &http,
                    &rate,
                    &user_agent,
                )
                .await;
            }
            Err(broadcast::error::RecvError::Closed) => {
                tracing::debug!(
                    plugin = PLUGIN_NAME,
                    "reactor: credential bus closed; exiting"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evo_plugin_sdk::contract::context::{
        CredentialFetchFuture, CredentialListingsFuture, CredentialMetadata,
        CredentialMutateFuture, CredentialRequestFuture, CredentialVaultError,
    };
    use std::sync::Mutex;
    use std::time::Duration;

    /// A vault that holds what a test puts in it and counts the keys it
    /// was asked for.
    struct FakeVault {
        value: Mutex<Result<Option<Vec<u8>>, CredentialVaultError>>,
        fetched: Mutex<Vec<String>>,
        changes: broadcast::Sender<CredentialChangeEvent>,
    }

    impl FakeVault {
        fn holding(value: Option<&str>) -> Arc<Self> {
            Arc::new(Self {
                value: Mutex::new(Ok(value.map(|v| v.as_bytes().to_vec()))),
                fetched: Mutex::new(Vec::new()),
                changes: broadcast::channel(16).0,
            })
        }
        fn set(&self, value: Result<Option<Vec<u8>>, CredentialVaultError>) {
            *self.value.lock().unwrap() = value;
        }
        fn fetched(&self) -> Vec<String> {
            self.fetched.lock().unwrap().clone()
        }
    }

    impl CredentialVaultHandle for FakeVault {
        fn fetch(&self, key: String) -> CredentialFetchFuture<'_> {
            self.fetched.lock().unwrap().push(key);
            let value = self.value.lock().unwrap().clone();
            Box::pin(async move { value })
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
            self.changes.subscribe()
        }
    }

    fn rig() -> (reqwest::Client, Arc<RateLimiter>) {
        (
            reqwest::Client::builder().build().unwrap(),
            Arc::new(RateLimiter::new(Duration::from_millis(1))),
        )
    }

    fn event(
        keys: &[&str],
        kind: CredentialChangeKind,
    ) -> CredentialChangeEvent {
        CredentialChangeEvent {
            changed_keys: keys.iter().map(|k| (*k).to_string()).collect(),
            kind,
        }
    }

    /// A slot holding a client built from `key`.
    fn slot_holding(key: &str) -> FanartSlot {
        let (http, rate) = rig();
        Arc::new(RwLock::new(build_fanart_client(
            &http,
            &rate,
            "evo/1.0 test",
            key.to_string(),
        )))
    }

    async fn apply(
        ev: &CredentialChangeEvent,
        vault: &Arc<FakeVault>,
        slot: &FanartSlot,
    ) {
        let (http, rate) = rig();
        let vault: Arc<dyn CredentialVaultHandle> = vault.clone();
        apply_credential_change(ev, &vault, slot, &http, &rate, "evo/1.0 test")
            .await;
    }

    #[tokio::test]
    async fn a_key_with_a_value_installs_the_client() {
        // Pin 1. No key at load, then the operator stores one.
        let vault = FakeVault::holding(Some("NEW_KEY"));
        let slot: FanartSlot = Arc::new(RwLock::new(None));
        apply(
            &event(&[FANART_VAULT_KEY], CredentialChangeKind::Put),
            &vault,
            &slot,
        )
        .await;
        assert!(slot.read().await.is_some(), "the new key installs a client");
        assert_eq!(vault.fetched(), vec![FANART_VAULT_KEY.to_string()]);

        // And a changed key replaces the client that was there.
        let slot = slot_holding("OLD_KEY");
        let before = slot.read().await.clone().unwrap();
        apply(
            &event(&[FANART_VAULT_KEY], CredentialChangeKind::Put),
            &vault,
            &slot,
        )
        .await;
        let after = slot.read().await.clone().unwrap();
        assert!(
            !Arc::ptr_eq(&before, &after),
            "a replaced key is a new client, not the old one kept"
        );
    }

    #[tokio::test]
    async fn an_empty_or_removed_key_clears_the_client() {
        // Pin 2. Removed.
        let vault = FakeVault::holding(None);
        let slot = slot_holding("OLD_KEY");
        apply(
            &event(&[FANART_VAULT_KEY], CredentialChangeKind::Delete),
            &vault,
            &slot,
        )
        .await;
        assert!(slot.read().await.is_none(), "a deleted key clears");
        assert!(
            vault.fetched().is_empty(),
            "a delete needs no read of the vault"
        );

        // Stored empty, or only blanks, or not text.
        for held in [
            Some(String::new()),
            Some("   ".to_string()),
            Some("\n".to_string()),
        ] {
            let vault = FakeVault::holding(held.as_deref());
            let slot = slot_holding("OLD_KEY");
            apply(
                &event(&[FANART_VAULT_KEY], CredentialChangeKind::Put),
                &vault,
                &slot,
            )
            .await;
            assert!(
                slot.read().await.is_none(),
                "an empty key ({held:?}) clears"
            );
        }
        let vault = FakeVault::holding(None);
        vault.set(Ok(Some(vec![0xff, 0xfe])));
        let slot = slot_holding("OLD_KEY");
        apply(
            &event(&[FANART_VAULT_KEY], CredentialChangeKind::Put),
            &vault,
            &slot,
        )
        .await;
        assert!(
            slot.read().await.is_none(),
            "a value that is not text clears"
        );

        // Stored, then gone from the vault by the time it is read.
        let vault = FakeVault::holding(None);
        let slot = slot_holding("OLD_KEY");
        apply(
            &event(&[FANART_VAULT_KEY], CredentialChangeKind::Put),
            &vault,
            &slot,
        )
        .await;
        assert!(slot.read().await.is_none(), "an absent row clears");
    }

    #[tokio::test]
    async fn any_other_key_leaves_the_client() {
        // Pin 3. The Discogs token, a Last.fm key, a near-miss name.
        let vault = FakeVault::holding(Some("NEW_KEY"));
        let slot = slot_holding("OLD_KEY");
        let before = slot.read().await.clone().unwrap();
        for kind in [CredentialChangeKind::Put, CredentialChangeKind::Delete] {
            for other in [
                "discogs_personal_access_token",
                "lastfm_api_key",
                "fanart_tv_personal_api_key_2",
                "FANART_TV_PERSONAL_API_KEY",
            ] {
                apply(&event(&[other], kind), &vault, &slot).await;
            }
        }
        let after = slot.read().await.clone().unwrap();
        assert!(Arc::ptr_eq(&before, &after), "the client is untouched");
        assert!(
            vault.fetched().is_empty(),
            "an event for another key reads nothing"
        );

        // And an empty slot stays empty.
        let empty: FanartSlot = Arc::new(RwLock::new(None));
        apply(
            &event(&["lastfm_api_key"], CredentialChangeKind::Put),
            &vault,
            &empty,
        )
        .await;
        assert!(empty.read().await.is_none());
    }

    #[tokio::test]
    async fn a_batch_naming_the_key_among_others_rebuilds_once() {
        let vault = FakeVault::holding(Some("NEW_KEY"));
        let slot: FanartSlot = Arc::new(RwLock::new(None));
        apply(
            &event(
                &["lastfm_api_key", FANART_VAULT_KEY],
                CredentialChangeKind::Put,
            ),
            &vault,
            &slot,
        )
        .await;
        assert!(slot.read().await.is_some());
        assert_eq!(vault.fetched(), vec![FANART_VAULT_KEY.to_string()]);
    }

    /// The event the glass produces: a delete by hash, naming no key.
    fn removed_by_hash() -> CredentialChangeEvent {
        event(&[], CredentialChangeKind::Delete)
    }

    #[tokio::test]
    async fn a_delete_naming_no_key_re_reads_and_clears_a_removed_key() {
        // The glass removes the fanart key by its hash: the vault no longer
        // holds it, so the client goes.
        let vault = FakeVault::holding(None);
        let slot = slot_holding("OLD_KEY");
        apply(&removed_by_hash(), &vault, &slot).await;
        assert!(slot.read().await.is_none(), "an absent key clears");
        assert_eq!(
            vault.fetched(),
            vec![FANART_VAULT_KEY.to_string()],
            "the vault is read, once, for the fanart key"
        );

        // Held empty, blank or not as text: cleared as well.
        for held in [Some(""), Some("   "), Some("\n")] {
            let vault = FakeVault::holding(held);
            let slot = slot_holding("OLD_KEY");
            apply(&removed_by_hash(), &vault, &slot).await;
            assert!(
                slot.read().await.is_none(),
                "an empty key ({held:?}) clears"
            );
        }
        let vault = FakeVault::holding(None);
        vault.set(Ok(Some(vec![0xff, 0xfe])));
        let slot = slot_holding("OLD_KEY");
        apply(&removed_by_hash(), &vault, &slot).await;
        assert!(
            slot.read().await.is_none(),
            "a value that is not text clears"
        );
    }

    #[tokio::test]
    async fn a_delete_naming_no_key_leaves_a_key_that_is_still_stored() {
        // Another key in this plugin's scope was the one removed: the
        // fanart key is still in the vault, so the source stays.
        let vault = FakeVault::holding(Some("STILL_THERE"));
        let slot = slot_holding("OLD_KEY");
        apply(&removed_by_hash(), &vault, &slot).await;
        assert!(
            slot.read().await.is_some(),
            "a key still stored is not cleared by an unnamed delete"
        );
        assert_eq!(vault.fetched(), vec![FANART_VAULT_KEY.to_string()]);

        // And an empty slot with a key stored picks it up.
        let empty: FanartSlot = Arc::new(RwLock::new(None));
        apply(&removed_by_hash(), &vault, &empty).await;
        assert!(empty.read().await.is_some());
    }

    #[tokio::test]
    async fn a_delete_naming_no_key_with_an_unreadable_vault_leaves_the_client()
    {
        let vault = FakeVault::holding(None);
        vault.set(Err(CredentialVaultError::Persistence("busy".into())));
        let slot = slot_holding("OLD_KEY");
        let before = slot.read().await.clone().unwrap();
        apply(&removed_by_hash(), &vault, &slot).await;
        let after = slot.read().await.clone().unwrap();
        assert!(Arc::ptr_eq(&before, &after));
    }

    #[tokio::test]
    async fn a_delete_naming_only_other_keys_leaves_the_client() {
        // Named keys, none of them the fanart key: not an unnamed delete.
        let vault = FakeVault::holding(None);
        let slot = slot_holding("OLD_KEY");
        let before = slot.read().await.clone().unwrap();
        for keys in [
            &["lastfm_api_key"][..],
            &["lastfm_api_key", "discogs_personal_access_token"][..],
        ] {
            apply(&event(keys, CredentialChangeKind::Delete), &vault, &slot)
                .await;
        }
        let after = slot.read().await.clone().unwrap();
        assert!(Arc::ptr_eq(&before, &after), "the client is untouched");
        assert!(
            vault.fetched().is_empty(),
            "a delete of other named keys reads nothing"
        );
    }

    #[tokio::test]
    async fn a_put_naming_no_key_does_nothing() {
        // Only a delete can arrive unnamed; an empty put is not one.
        let vault = FakeVault::holding(Some("NEW_KEY"));
        let slot = slot_holding("OLD_KEY");
        let before = slot.read().await.clone().unwrap();
        apply(&event(&[], CredentialChangeKind::Put), &vault, &slot).await;
        let after = slot.read().await.clone().unwrap();
        assert!(Arc::ptr_eq(&before, &after));
        assert!(vault.fetched().is_empty());
    }

    #[tokio::test]
    async fn the_reactor_clears_the_client_on_a_delete_by_hash() {
        let vault = FakeVault::holding(None);
        let slot = slot_holding("OLD_KEY");
        let (http, rate) = rig();
        let dynvault: Arc<dyn CredentialVaultHandle> = vault.clone();
        let task = tokio::spawn(fanart_credential_reactor(
            vault.subscribe_changes(),
            dynvault,
            Arc::clone(&slot),
            http,
            rate,
            "evo/1.0 test".to_string(),
        ));
        vault.changes.send(removed_by_hash()).unwrap();
        wait_for(|| slot.try_read().is_ok_and(|g| g.is_none())).await;
        task.abort();
    }

    /// Records the WARN events a closure emits, as their message text.
    struct Warnings(Arc<Mutex<Vec<String>>>);

    struct MessageOf(String);
    impl tracing::field::Visit for MessageOf {
        fn record_debug(
            &mut self,
            field: &tracing::field::Field,
            value: &dyn std::fmt::Debug,
        ) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl tracing::Subscriber for Warnings {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(
            &self,
            _: &tracing::span::Attributes<'_>,
        ) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {
        }
        fn record_follows_from(
            &self,
            _: &tracing::span::Id,
            _: &tracing::span::Id,
        ) {
        }
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                let mut m = MessageOf(String::new());
                event.record(&mut m);
                self.0.lock().unwrap().push(m.0);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn capture_warnings(
    ) -> (Arc<Mutex<Vec<String>>>, tracing::subscriber::DefaultGuard) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let guard =
            tracing::subscriber::set_default(Warnings(Arc::clone(&seen)));
        // A parallel test can emit this same warning with no subscriber.
        // Tracing then caches the callsite as Interest::never for the
        // whole process, and this subscriber never hears it. Recompute
        // on this thread, where the subscriber is the default.
        tracing::callsite::rebuild_interest_cache();
        (seen, guard)
    }

    async fn apply_while_capturing(
        ev: &CredentialChangeEvent,
        vault: &Arc<FakeVault>,
        slot: &FanartSlot,
    ) {
        // The callsite may be registered by another thread after the
        // subscriber was installed. Recompute again immediately before
        // the event.
        tracing::callsite::rebuild_interest_cache();
        apply(ev, vault, slot).await;
    }

    #[test]
    fn the_not_text_warning_says_the_value_is_not_text_and_the_client_is_cleared(
    ) {
        assert!(VALUE_NOT_TEXT.contains("not text"));
        assert!(VALUE_NOT_TEXT.contains("cleared"));
        assert!(!VALUE_NOT_TEXT.contains("disabled"));
        assert!(!VALUE_NOT_TEXT.contains("absent"));
        assert!(!VALUE_NOT_TEXT.contains("stays"));
    }

    // set_default is thread-local. A multi-thread runtime can emit the
    // warning on a worker that does not have this subscriber.
    #[tokio::test(flavor = "current_thread")]
    async fn a_non_text_value_warns_that_it_is_not_text_and_clears_a_live_client(
    ) {
        let (seen, _guard) = capture_warnings();
        let vault = FakeVault::holding(None);
        vault.set(Ok(Some(vec![0xff, 0xfe])));
        let slot = slot_holding("OLD_KEY");
        apply_while_capturing(
            &event(&[FANART_VAULT_KEY], CredentialChangeKind::Put),
            &vault,
            &slot,
        )
        .await;
        assert!(slot.read().await.is_none(), "a non-text value clears");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![VALUE_NOT_TEXT.to_string()],
            "exactly the not-text warning, worded as pinned"
        );
    }

    // set_default is thread-local. A multi-thread runtime can emit the
    // warning on a worker that does not have this subscriber.
    #[tokio::test(flavor = "current_thread")]
    async fn an_unreadable_vault_leaves_the_client_and_does_not_warn_not_text()
    {
        let (seen, _guard) = capture_warnings();
        let vault = FakeVault::holding(None);
        vault.set(Err(CredentialVaultError::Persistence("busy".into())));
        let slot = slot_holding("OLD_KEY");
        apply_while_capturing(
            &event(&[FANART_VAULT_KEY], CredentialChangeKind::Put),
            &vault,
            &slot,
        )
        .await;
        assert!(slot.read().await.is_some(), "an unreadable vault leaves it");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![VAULT_READ_FAILED.to_string()],
            "the failed-read warning, not the not-text one"
        );
    }

    #[test]
    fn the_failed_read_warning_does_not_claim_the_source_is_disabled() {
        assert!(VAULT_READ_FAILED.contains("vault read failed"));
        assert!(VAULT_READ_FAILED.contains("left as it was"));
        assert!(
            !VAULT_READ_FAILED.contains("disabled"),
            "with a client installed the source is not disabled"
        );
    }

    #[tokio::test]
    async fn an_unreadable_vault_leaves_the_client() {
        let vault = FakeVault::holding(None);
        vault.set(Err(CredentialVaultError::Persistence("busy".into())));
        let slot = slot_holding("OLD_KEY");
        let before = slot.read().await.clone().unwrap();
        apply(
            &event(&[FANART_VAULT_KEY], CredentialChangeKind::Put),
            &vault,
            &slot,
        )
        .await;
        let after = slot.read().await.clone().unwrap();
        assert!(
            Arc::ptr_eq(&before, &after),
            "a failed read says nothing about the key"
        );
    }

    #[tokio::test]
    async fn the_reactor_applies_an_event_from_the_bus() {
        let vault = FakeVault::holding(Some("NEW_KEY"));
        let slot: FanartSlot = Arc::new(RwLock::new(None));
        let (http, rate) = rig();
        let dynvault: Arc<dyn CredentialVaultHandle> = vault.clone();
        let task = tokio::spawn(fanart_credential_reactor(
            vault.subscribe_changes(),
            dynvault,
            Arc::clone(&slot),
            http,
            rate,
            "evo/1.0 test".to_string(),
        ));

        vault
            .changes
            .send(event(&[FANART_VAULT_KEY], CredentialChangeKind::Put))
            .unwrap();
        wait_for(|| slot.try_read().is_ok_and(|g| g.is_some())).await;

        vault
            .changes
            .send(event(&[FANART_VAULT_KEY], CredentialChangeKind::Delete))
            .unwrap();
        wait_for(|| slot.try_read().is_ok_and(|g| g.is_none())).await;
        task.abort();
    }

    #[tokio::test]
    async fn the_reactor_ends_when_the_framework_closes_the_bus() {
        let vault = FakeVault::holding(Some("KEY"));
        let slot: FanartSlot = Arc::new(RwLock::new(None));
        let (http, rate) = rig();
        let (tx, rx) = broadcast::channel(4);
        let dynvault: Arc<dyn CredentialVaultHandle> = vault;
        let task = tokio::spawn(fanart_credential_reactor(
            rx,
            dynvault,
            slot,
            http,
            rate,
            "evo/1.0 test".to_string(),
        ));
        drop(tx);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("the reactor ends when the bus closes")
            .unwrap();
    }

    #[tokio::test]
    async fn a_lagged_reactor_re_reads_the_key() {
        // A burst overruns the receiver before the reactor reads it; the
        // dropped events may have included the key's, so the vault is read.
        let vault = FakeVault::holding(Some("NEW_KEY"));
        let slot: FanartSlot = Arc::new(RwLock::new(None));
        let (http, rate) = rig();
        let (tx, rx) = broadcast::channel(1);
        for _ in 0..3 {
            tx.send(event(&["lastfm_api_key"], CredentialChangeKind::Put))
                .unwrap();
        }
        let dynvault: Arc<dyn CredentialVaultHandle> = vault;
        let task = tokio::spawn(fanart_credential_reactor(
            rx,
            dynvault,
            Arc::clone(&slot),
            http,
            rate,
            "evo/1.0 test".to_string(),
        ));
        wait_for(|| slot.try_read().is_ok_and(|g| g.is_some())).await;
        task.abort();
    }

    #[tokio::test]
    async fn unload_clears_the_client_and_stops_the_reactor() {
        use crate::ArtworkOnlinePlugin;
        use evo_plugin_sdk::contract::Plugin;

        let vault = FakeVault::holding(Some("KEY"));
        let mut plugin = ArtworkOnlinePlugin::new();
        let (http, rate) = rig();
        *plugin.fanart_client.write().await =
            build_fanart_client(&http, &rate, "evo/1.0 test", "KEY".into());
        let dynvault: Arc<dyn CredentialVaultHandle> = vault.clone();
        plugin
            .reactor_tasks
            .push(tokio::spawn(fanart_credential_reactor(
                vault.subscribe_changes(),
                dynvault,
                Arc::clone(&plugin.fanart_client),
                http,
                rate,
                "evo/1.0 test".to_string(),
            )));
        assert_eq!(vault.changes.receiver_count(), 1);

        plugin.unload().await.unwrap();

        assert!(plugin.fanart_client.read().await.is_none());
        assert!(plugin.reactor_tasks.is_empty());
        // The aborted task drops its subscription: nothing listens now.
        wait_for(|| vault.changes.receiver_count() == 0).await;
    }

    async fn wait_for(mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the condition did not hold within 2 s");
    }
}
