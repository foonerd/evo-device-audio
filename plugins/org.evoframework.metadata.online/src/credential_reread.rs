// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! Reading the three keyed-provider credentials from the vault.
//!
//! A key is read three ways: it holds a value, it is absent (no row, an
//! empty or blank value, or a value that is not text), or the vault could
//! not be read. A failed read says nothing about the key, so it is never
//! reported as an absent one: the client is left as it was.
//!
//! Two paths use this. A put that names one of the keys reads that key.
//! And the credential screen removes a credential by its hash, so the
//! framework then publishes a delete with an empty list of changed keys,
//! because the raw key is not recoverable: any of the three may have been
//! the one removed, so each is read again. In both an absent, empty or
//! non-text key clears that client, a key with a value installs one, and a
//! key that cannot be read leaves its client alone. A key that is still
//! stored is not cleared.
//!
//! This is not `resolve_credential_from_vault`, which turns a failed read
//! into "no key" and is used at load.

use std::sync::Arc;

use evo_online_providers::{
    discogs::DiscogsClient, genius::GeniusClient, lastfm::LastfmClient,
};
use evo_plugin_sdk::contract::context::CredentialVaultHandle;
use tokio::sync::RwLock;

use crate::config::PluginConfig;
use crate::{
    build_discogs_client, build_genius_client, build_lastfm_client,
    DISCOGS_VAULT_KEY, GENIUS_VAULT_KEY, LASTFM_VAULT_KEY, PLUGIN_NAME,
};

/// Logged when the vault cannot be read for a key. It says only that the
/// read failed and the client is left as it was; it does not say the key
/// is gone or the source disabled.
const KEY_READ_FAILED: &str = "credential vault read failed; the provider \
     client is left as it was";

/// What the vault held under a key when asked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyRead {
    /// A key with a value.
    Present(String),
    /// No row, an empty or blank value, or a value that is not text.
    Absent,
    /// The vault could not be read. Says nothing about the key.
    Unreadable,
}

/// Read `key` from the vault, telling a failed read from an absent key.
pub(crate) async fn read_key(
    vault: &Arc<dyn CredentialVaultHandle>,
    key: &str,
) -> KeyRead {
    match vault.fetch(key.to_string()).await {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(s) if !s.trim().is_empty() => KeyRead::Present(s),
            Ok(_) => KeyRead::Absent,
            Err(_) => KeyRead::Absent,
        },
        Ok(None) => KeyRead::Absent,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                key = key,
                error = %e,
                "{KEY_READ_FAILED}"
            );
            KeyRead::Unreadable
        }
    }
}

/// Settle the three keyed-provider clients against what the vault holds
/// now. The caller re-applies credential authority afterwards, as it does
/// for every credential event.
pub(crate) async fn reconcile_after_unnamed_delete(
    vault: &Arc<dyn CredentialVaultHandle>,
    lastfm_slot: &RwLock<Option<LastfmClient>>,
    discogs_slot: &RwLock<Option<DiscogsClient>>,
    genius_slot: &RwLock<Option<GeniusClient>>,
    http: &evo_online_providers::HttpClient,
    config: &PluginConfig,
) {
    match read_key(vault, LASTFM_VAULT_KEY).await {
        KeyRead::Present(key) => {
            *lastfm_slot.write().await =
                Some(build_lastfm_client(http, config, key));
        }
        KeyRead::Absent => *lastfm_slot.write().await = None,
        KeyRead::Unreadable => {}
    }
    match read_key(vault, DISCOGS_VAULT_KEY).await {
        KeyRead::Present(key) => {
            *discogs_slot.write().await =
                build_discogs_client(http, config, key);
        }
        KeyRead::Absent => *discogs_slot.write().await = None,
        KeyRead::Unreadable => {}
    }
    match read_key(vault, GENIUS_VAULT_KEY).await {
        KeyRead::Present(key) => {
            *genius_slot.write().await = build_genius_client(http, config, key);
        }
        KeyRead::Absent => *genius_slot.write().await = None,
        KeyRead::Unreadable => {}
    }
    let lastfm_wired = lastfm_slot.read().await.is_some();
    let discogs_wired = discogs_slot.read().await.is_some();
    let genius_wired = genius_slot.read().await.is_some();
    tracing::info!(
        plugin = PLUGIN_NAME,
        lastfm_wired,
        discogs_wired,
        genius_wired,
        "reactor: delete named no key; re-read the keyed-provider clients"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cascade::{ProviderConfig, ProviderId};
    use evo_plugin_sdk::contract::context::{
        CredentialChangeEvent, CredentialChangeKind, CredentialFetchFuture,
        CredentialListingsFuture, CredentialMetadata, CredentialMutateFuture,
        CredentialRequestFuture, CredentialVaultError,
    };
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::broadcast;

    type Held = Result<Option<Vec<u8>>, CredentialVaultError>;

    /// A vault that holds what a test puts in it, key by key, and records
    /// the keys it was asked for.
    struct FakeVault {
        held: Mutex<HashMap<String, Held>>,
        fetched: Mutex<Vec<String>>,
        changes: broadcast::Sender<CredentialChangeEvent>,
    }

    impl FakeVault {
        fn holding(keys: &[(&str, &str)]) -> Arc<Self> {
            let v = Arc::new(Self {
                held: Mutex::new(HashMap::new()),
                fetched: Mutex::new(Vec::new()),
                changes: broadcast::channel(16).0,
            });
            for (k, val) in keys {
                v.set(k, Ok(Some(val.as_bytes().to_vec())));
            }
            v
        }
        fn set(&self, key: &str, held: Held) {
            self.held.lock().unwrap().insert(key.to_string(), held);
        }
        fn remove(&self, key: &str) {
            self.held.lock().unwrap().remove(key);
        }
        fn fetched(&self) -> Vec<String> {
            let mut f = self.fetched.lock().unwrap().clone();
            f.sort();
            f
        }
    }

    impl CredentialVaultHandle for FakeVault {
        fn fetch(&self, key: String) -> CredentialFetchFuture<'_> {
            let held = self
                .held
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or(Ok(None));
            self.fetched.lock().unwrap().push(key);
            Box::pin(async move { held })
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

    /// The three client slots, each holding a client or not.
    struct Slots {
        lastfm: Arc<RwLock<Option<LastfmClient>>>,
        discogs: Arc<RwLock<Option<DiscogsClient>>>,
        genius: Arc<RwLock<Option<GeniusClient>>>,
        http: evo_online_providers::HttpClient,
        config: PluginConfig,
    }

    impl Slots {
        /// Every slot holds a client, as after a load with all three keys.
        fn all_wired() -> Self {
            let s = Self::none_wired();
            let (http, config) = (&s.http, &s.config);
            *s.lastfm.try_write().unwrap() =
                Some(build_lastfm_client(http, config, "L".into()));
            *s.discogs.try_write().unwrap() =
                build_discogs_client(http, config, "D".into());
            *s.genius.try_write().unwrap() =
                build_genius_client(http, config, "G".into());
            s
        }
        fn none_wired() -> Self {
            Self {
                lastfm: Arc::new(RwLock::new(None)),
                discogs: Arc::new(RwLock::new(None)),
                genius: Arc::new(RwLock::new(None)),
                http: evo_online_providers::HttpClient::builder()
                    .build()
                    .unwrap(),
                config: PluginConfig::defaults(),
            }
        }
        async fn wired(&self) -> (bool, bool, bool) {
            (
                self.lastfm.read().await.is_some(),
                self.discogs.read().await.is_some(),
                self.genius.read().await.is_some(),
            )
        }
        async fn reconcile(&self, vault: &Arc<FakeVault>) {
            let vault: Arc<dyn CredentialVaultHandle> = vault.clone();
            reconcile_after_unnamed_delete(
                &vault,
                &self.lastfm,
                &self.discogs,
                &self.genius,
                &self.http,
                &self.config,
            )
            .await;
        }
    }

    const ALL: [&str; 3] =
        [LASTFM_VAULT_KEY, DISCOGS_VAULT_KEY, GENIUS_VAULT_KEY];

    fn sorted(keys: &[&str]) -> Vec<String> {
        let mut v: Vec<String> =
            keys.iter().map(|k| (*k).to_string()).collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn an_unnamed_delete_clears_each_key_that_is_gone_one_at_a_time() {
        // The vault holds two of the three; the glass removed the third.
        for gone in 0..3 {
            let mut keep: Vec<(&str, &str)> = Vec::new();
            for (i, k) in ALL.iter().enumerate() {
                if i != gone {
                    keep.push((k, "VALUE"));
                }
            }
            let vault = FakeVault::holding(&keep);
            let slots = Slots::all_wired();
            slots.reconcile(&vault).await;
            let mut expect = [true, true, true];
            expect[gone] = false;
            assert_eq!(
                slots.wired().await,
                (expect[0], expect[1], expect[2]),
                "only {} is cleared",
                ALL[gone]
            );
            assert_eq!(vault.fetched(), sorted(&ALL), "each key is re-read");
        }
    }

    #[tokio::test]
    async fn an_unnamed_delete_does_not_clear_all_three_because_the_list_was_empty(
    ) {
        let vault = FakeVault::holding(&[
            (LASTFM_VAULT_KEY, "L"),
            (DISCOGS_VAULT_KEY, "D"),
            (GENIUS_VAULT_KEY, "G"),
        ]);
        let slots = Slots::all_wired();
        slots.reconcile(&vault).await;
        assert_eq!(slots.wired().await, (true, true, true));
    }

    #[tokio::test]
    async fn an_empty_blank_or_non_text_key_clears_that_client() {
        for (label, held) in [
            ("empty", Ok(Some(Vec::new()))),
            ("blank", Ok(Some(b"   ".to_vec()))),
            ("newline", Ok(Some(b"\n".to_vec()))),
            ("non-text", Ok(Some(vec![0xff, 0xfe]))),
        ] {
            for (i, key) in ALL.iter().enumerate() {
                let vault = FakeVault::holding(&[
                    (LASTFM_VAULT_KEY, "L"),
                    (DISCOGS_VAULT_KEY, "D"),
                    (GENIUS_VAULT_KEY, "G"),
                ]);
                vault.set(key, held.clone());
                let slots = Slots::all_wired();
                slots.reconcile(&vault).await;
                let mut expect = [true, true, true];
                expect[i] = false;
                assert_eq!(
                    slots.wired().await,
                    (expect[0], expect[1], expect[2]),
                    "a {label} {key} clears only that client"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_key_with_a_value_installs_a_client_where_there_was_none() {
        let vault = FakeVault::holding(&[
            (LASTFM_VAULT_KEY, "L"),
            (GENIUS_VAULT_KEY, "G"),
        ]);
        let slots = Slots::none_wired();
        slots.reconcile(&vault).await;
        assert_eq!(slots.wired().await, (true, false, true));
    }

    #[tokio::test]
    async fn an_unreadable_key_leaves_its_client_and_the_others_still_settle() {
        for (i, key) in ALL.iter().enumerate() {
            // The key that cannot be read is unreadable; the other two
            // are gone from the vault.
            let vault = FakeVault::holding(&[]);
            vault.set(
                key,
                Err(CredentialVaultError::Persistence("busy".into())),
            );
            let slots = Slots::all_wired();
            slots.reconcile(&vault).await;
            let mut expect = [false, false, false];
            expect[i] = true;
            assert_eq!(
                slots.wired().await,
                (expect[0], expect[1], expect[2]),
                "an unreadable {key} keeps its client; the others, absent, clear"
            );
        }
    }

    #[tokio::test]
    async fn an_unreadable_key_installs_nothing() {
        let vault = FakeVault::holding(&[]);
        for key in ALL {
            vault.set(
                key,
                Err(CredentialVaultError::Persistence("busy".into())),
            );
        }
        let slots = Slots::none_wired();
        slots.reconcile(&vault).await;
        assert_eq!(slots.wired().await, (false, false, false));
    }

    #[test]
    fn the_failed_read_warning_does_not_say_the_key_is_gone_or_disabled() {
        assert!(KEY_READ_FAILED.contains("read failed"));
        assert!(KEY_READ_FAILED.contains("left as it was"));
        assert!(!KEY_READ_FAILED.contains("disabled"));
        assert!(!KEY_READ_FAILED.contains("no key"));
    }

    // ---- through the reactor ----------------------------------------

    /// Spawn the real reactor over `vault`, with every provider on and
    /// nothing explicitly toggled unless `explicit` says so.
    async fn reactor_over(
        vault: &Arc<FakeVault>,
        slots: &Slots,
        explicit: &[ProviderId],
    ) -> (tokio::task::JoinHandle<()>, Arc<RwLock<ProviderConfig>>) {
        // Every keyed provider starts on, as after a load with all three
        // keys stored, so a change in an enable bit is the reactor's.
        let mut initial = ProviderConfig::defaults();
        for p in [ProviderId::Lastfm, ProviderId::Discogs, ProviderId::Genius] {
            let mut f = initial.flags(p);
            f.enabled = true;
            initial.set_flags(p, f);
        }
        let provider_config = Arc::new(RwLock::new(initial));
        let explicit: HashSet<ProviderId> = explicit.iter().copied().collect();
        let dynvault: Arc<dyn CredentialVaultHandle> = vault.clone();
        let task = tokio::spawn(crate::credential_reactor(
            vault.changes.subscribe(),
            dynvault,
            Arc::clone(&slots.lastfm),
            Arc::clone(&slots.discogs),
            Arc::clone(&slots.genius),
            slots.http.clone(),
            slots.config.clone(),
            Arc::clone(&provider_config),
            Arc::new(RwLock::new(explicit)),
        ));
        (task, provider_config)
    }

    async fn enabled(cfg: &Arc<RwLock<ProviderConfig>>) -> (bool, bool, bool) {
        let g = cfg.read().await;
        (
            g.flags(ProviderId::Lastfm).enabled,
            g.flags(ProviderId::Discogs).enabled,
            g.flags(ProviderId::Genius).enabled,
        )
    }

    async fn wait_for<F: std::future::Future<Output = bool>>(
        mut done: impl FnMut() -> F,
    ) {
        for _ in 0..200 {
            if done().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the reactor did not settle within 2 s");
    }

    fn unnamed_delete() -> CredentialChangeEvent {
        CredentialChangeEvent {
            changed_keys: Vec::new(),
            kind: CredentialChangeKind::Delete,
        }
    }

    #[tokio::test]
    async fn the_reactor_settles_the_clients_and_re_applies_credential_authority(
    ) {
        // Discogs was removed from the glass; Last.fm and Genius remain.
        let vault = FakeVault::holding(&[
            (LASTFM_VAULT_KEY, "L"),
            (GENIUS_VAULT_KEY, "G"),
        ]);
        let slots = Slots::all_wired();
        let (task, cfg) = reactor_over(&vault, &slots, &[]).await;
        vault.changes.send(unnamed_delete()).unwrap();
        wait_for(|| async { !enabled(&cfg).await.1 }).await;
        assert_eq!(slots.wired().await, (true, false, true));
        assert_eq!(
            enabled(&cfg).await,
            (true, false, true),
            "the enable bits follow the clients"
        );
        task.abort();
    }

    const PROVIDERS: [ProviderId; 3] =
        [ProviderId::Lastfm, ProviderId::Discogs, ProviderId::Genius];

    async fn set_bit(
        cfg: &Arc<RwLock<ProviderConfig>>,
        provider: ProviderId,
        on: bool,
    ) {
        let mut g = cfg.write().await;
        let mut f = g.flags(provider);
        f.enabled = on;
        g.set_flags(provider, f);
    }

    fn bit(tuple: (bool, bool, bool), i: usize) -> bool {
        [tuple.0, tuple.1, tuple.2][i]
    }

    fn put_naming(key: &str) -> CredentialChangeEvent {
        CredentialChangeEvent {
            changed_keys: vec![key.to_string()],
            kind: CredentialChangeKind::Put,
        }
    }

    fn vault_holding_all() -> Arc<FakeVault> {
        FakeVault::holding(&[
            (LASTFM_VAULT_KEY, "L"),
            (DISCOGS_VAULT_KEY, "D"),
            (GENIUS_VAULT_KEY, "G"),
        ])
    }

    #[tokio::test]
    async fn a_failed_read_on_a_named_put_leaves_that_client_and_the_other_two()
    {
        for (i, key) in ALL.iter().enumerate() {
            let vault = vault_holding_all();
            vault.set(
                key,
                Err(CredentialVaultError::Persistence("busy".into())),
            );
            let slots = Slots::all_wired();
            let (task, cfg) = reactor_over(&vault, &slots, &[]).await;
            // The reactor re-applies credential authority after the put. If
            // the client is left, that turns this bit back on; if it were
            // cleared, the bit would stay off. That is the signal.
            set_bit(&cfg, PROVIDERS[i], false).await;
            vault.changes.send(put_naming(key)).unwrap();
            wait_for(|| async { bit(enabled(&cfg).await, i) }).await;
            assert_eq!(
                slots.wired().await,
                (true, true, true),
                "a failed read of {key} clears no client"
            );
            assert_eq!(
                vault.fetched(),
                vec![(*key).to_string()],
                "only {key} was read; the other two are untouched"
            );
            task.abort();
        }
    }

    #[tokio::test]
    async fn an_absent_empty_blank_or_non_text_value_on_a_named_put_clears_only_that_client(
    ) {
        for (label, held) in [
            ("absent", None),
            ("empty", Some(Vec::new())),
            ("blank", Some(b"   ".to_vec())),
            ("non-text", Some(vec![0xff, 0xfe])),
        ] {
            for (i, key) in ALL.iter().enumerate() {
                let vault = vault_holding_all();
                match &held {
                    Some(bytes) => vault.set(key, Ok(Some(bytes.clone()))),
                    None => vault.remove(key),
                }
                let slots = Slots::all_wired();
                let (task, cfg) = reactor_over(&vault, &slots, &[]).await;
                vault.changes.send(put_naming(key)).unwrap();
                wait_for(|| async { !bit(enabled(&cfg).await, i) }).await;
                let mut expect = [true, true, true];
                expect[i] = false;
                assert_eq!(
                    slots.wired().await,
                    (expect[0], expect[1], expect[2]),
                    "a {label} {key} on a put clears only that client"
                );
                assert_eq!(vault.fetched(), vec![(*key).to_string()]);
                task.abort();
            }
        }
    }

    #[tokio::test]
    async fn a_value_on_a_named_put_installs_that_client() {
        for (i, key) in ALL.iter().enumerate() {
            let vault = vault_holding_all();
            let slots = Slots::all_wired();
            match i {
                0 => *slots.lastfm.write().await = None,
                1 => *slots.discogs.write().await = None,
                _ => *slots.genius.write().await = None,
            }
            let (task, cfg) = reactor_over(&vault, &slots, &[]).await;
            set_bit(&cfg, PROVIDERS[i], false).await;
            vault.changes.send(put_naming(key)).unwrap();
            wait_for(|| async { bit(enabled(&cfg).await, i) }).await;
            assert_eq!(
                slots.wired().await,
                (true, true, true),
                "a value for {key} installs its client"
            );
            assert_eq!(vault.fetched(), vec![(*key).to_string()]);
            task.abort();
        }
    }

    #[tokio::test]
    async fn an_explicit_off_stays_off_on_a_named_put_with_a_value() {
        let vault = vault_holding_all();
        let slots = Slots::all_wired();
        let (task, cfg) =
            reactor_over(&vault, &slots, &[ProviderId::Discogs]).await;
        set_bit(&cfg, ProviderId::Discogs, false).await;
        // Last.fm's bit is the signal that the reactor has re-applied
        // authority after the put: it is off here and a wired client turns
        // it on.
        set_bit(&cfg, ProviderId::Lastfm, false).await;
        vault.changes.send(put_naming(DISCOGS_VAULT_KEY)).unwrap();
        wait_for(|| async { enabled(&cfg).await.0 }).await;
        assert!(
            !enabled(&cfg).await.1,
            "Discogs stays off by the operator's choice"
        );
        assert!(slots.discogs.read().await.is_some(), "its client is kept");
        task.abort();
    }

    #[tokio::test]
    async fn an_explicit_off_stays_off_when_its_key_is_still_stored() {
        let vault = FakeVault::holding(&[
            (LASTFM_VAULT_KEY, "L"),
            (DISCOGS_VAULT_KEY, "D"),
            (GENIUS_VAULT_KEY, "G"),
        ]);
        let slots = Slots::all_wired();
        let (task, cfg) =
            reactor_over(&vault, &slots, &[ProviderId::Discogs]).await;
        {
            // The operator turned Discogs off.
            let mut g = cfg.write().await;
            let mut f = g.flags(ProviderId::Discogs);
            f.enabled = false;
            g.set_flags(ProviderId::Discogs, f);
        }
        // Something else is removed; Genius goes.
        vault.remove(GENIUS_VAULT_KEY);
        vault.changes.send(unnamed_delete()).unwrap();
        wait_for(|| async { !enabled(&cfg).await.2 }).await;
        assert_eq!(
            enabled(&cfg).await,
            (true, false, false),
            "Discogs stays off by the operator's choice; Genius follows its key"
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_delete_naming_one_key_leaves_the_other_two_and_reads_nothing() {
        // The existing path: named, so no re-read of the others.
        let vault = FakeVault::holding(&[
            (LASTFM_VAULT_KEY, "L"),
            (DISCOGS_VAULT_KEY, "D"),
            (GENIUS_VAULT_KEY, "G"),
        ]);
        let slots = Slots::all_wired();
        let (task, cfg) = reactor_over(&vault, &slots, &[]).await;
        vault
            .changes
            .send(CredentialChangeEvent {
                changed_keys: vec![DISCOGS_VAULT_KEY.to_string()],
                kind: CredentialChangeKind::Delete,
            })
            .unwrap();
        wait_for(|| async { !enabled(&cfg).await.1 }).await;
        assert_eq!(
            slots.wired().await,
            (true, false, true),
            "only the named key's client is cleared"
        );
        assert!(
            vault.fetched().is_empty(),
            "a delete that names a key reads nothing"
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_put_with_no_names_and_a_delete_of_an_unrelated_key_read_nothing()
    {
        let vault = FakeVault::holding(&[]);
        let slots = Slots::all_wired();
        let (task, cfg) = reactor_over(&vault, &slots, &[]).await;
        for ev in [
            CredentialChangeEvent {
                changed_keys: Vec::new(),
                kind: CredentialChangeKind::Put,
            },
            CredentialChangeEvent {
                changed_keys: vec!["fanart_tv_personal_api_key".to_string()],
                kind: CredentialChangeKind::Delete,
            },
        ] {
            vault.changes.send(ev).unwrap();
        }
        // The reactor re-applies authority after every event; wait for
        // the second one by sending a marker the reactor will act on.
        vault.set(LASTFM_VAULT_KEY, Ok(Some(b"L".to_vec())));
        vault
            .changes
            .send(CredentialChangeEvent {
                changed_keys: vec![LASTFM_VAULT_KEY.to_string()],
                kind: CredentialChangeKind::Put,
            })
            .unwrap();
        wait_for(|| async { vault.fetched().len() == 1 }).await;
        assert_eq!(
            vault.fetched(),
            vec![LASTFM_VAULT_KEY.to_string()],
            "only the marker was read"
        );
        assert_eq!(slots.wired().await, (true, true, true));
        let _ = cfg;
        task.abort();
    }
}
