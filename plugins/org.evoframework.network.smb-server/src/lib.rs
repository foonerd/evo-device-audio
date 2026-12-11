// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! # org-evoframework-network-smb-server
//!
//! Framework-reference plugin that stocks the SMB-server verb
//! subset on the `networking.shares` shelf. Owns the persisted
//! SMB-server configuration (enabled toggle + `server min
//! protocol` selector + operator-defined `extra_shares` + SMB
//! users), renders `smb.conf` from that state, validates via
//! `testparm -s`, installs over `/etc/samba/smb.conf`, restarts
//! `smbd`, and manages SMB users via `evo-smb-user-sync`
//! (nologin NSS + Samba passdb). Publishes the reactive
//! `system_smb_server` subject on every apply / user_add /
//! user_revoke transition.
//!
//! Sibling plugin `org.evoframework.network.shares` stocks the
//! share-management + discovery verb subset on the same shelf;
//! the framework's multi-occupant router partitions verbs
//! across the two plugins.
//!
//! ## Share inventory (normative)
//!
//! Stock music shares, delivery shares (`evo-plugins-stage`,
//! `Uploads`), allow/deny prefixes, forbidden LAN names, and
//! sole-ownership of `/etc/samba/smb.conf` are pinned in
//! [`docs/SAMBA-SHARES.md`](../docs/SAMBA-SHARES.md), which
//! carries the audio-distribution binding. Do not re-derive
//! the share list from comments or chat.
//!
//! ## Path allowlist
//!
//! Every `extra_share` whose `path` does not begin with a
//! prefix in the runtime's allowlist is refused with a
//! structured [`runtime::RefusedSetting`] surfaced on the
//! [`runtime::ApplyReport`] response — the operator UI renders
//! the refusal inline against the row rather than as a generic
//! form-level error. Default prefixes MUST match
//! `docs/SAMBA-SHARES.md` (evo music plane + uploads + plugin
//! stage — not classic Volumio `/data` / `/mnt` paths).
//!
//! ## Sudoers grant
//!
//! testparm + `evo-smb-user-sync` + `systemctl restart smbd`
//! are invoked under the narrow `EVO_SAMBA_SERVER_CONFIG` +
//! `EVO_SAMBA_SERVER_USERS` + `EVO_SAMBA_SERVER_RESTART`
//! Cmnd_Aliases shipped in
//! `dist/sudoers.d/evo-samba-server.in`. Bootstrap installs
//! the wrapper to `/usr/local/bin/evo-smb-user-sync` and the
//! sudoers drop-in at mode 0440 root:root.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![allow(clippy::manual_async_fn)]

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use evo_plugin_sdk::contract::context::CredentialVaultHandle;
use evo_plugin_sdk::contract::{
    BuildInfo, HealthReport, LoadContext, Plugin, PluginDescription,
    PluginError, PluginIdentity, Request, Respondent, Response,
    RuntimeCapabilities,
};
use evo_plugin_sdk::Manifest;

pub mod runtime;

use runtime::{
    is_smb_server_verb, NoSmbCredentialFetcher, SambaServerRuntime,
    SmbCredentialFetcher, VerbDispatchError, SMB_SERVER_VERBS,
};

/// Vault-backed credential fetcher — the production wiring for
/// [`SmbCredentialFetcher`]. Adapts the plugin's
/// [`CredentialVaultHandle`] (namespaced per-plugin by the
/// framework at load) into the smb-server runtime's read +
/// delete surface. The `credential_key` the operator UI staged
/// via the framework `credential_put` wire op is the same key
/// passed to `user_add`; this fetcher reads it back verbatim.
struct VaultBackedSmbFetcher {
    vault: Arc<dyn CredentialVaultHandle>,
}

#[async_trait]
impl SmbCredentialFetcher for VaultBackedSmbFetcher {
    async fn fetch_password(&self, key: &str) -> Option<Vec<u8>> {
        match self.vault.fetch(key.to_string()).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    key = %key,
                    error = %e,
                    "credential vault fetch failed"
                );
                None
            }
        }
    }

    async fn delete_password(&self, key: &str) -> Result<(), String> {
        self.vault
            .delete(key.to_string())
            .await
            .map_err(|e| format!("{e}"))
    }

    fn is_operator_wired(&self) -> bool {
        true
    }
}

/// Embedded manifest source.
pub const MANIFEST_TOML: &str = include_str!("../manifest.toml");

/// Plugin name (reverse-DNS); same as manifest and tests.
pub const PLUGIN_NAME: &str = "org.evoframework.network.smb-server";

/// Parse the embedded [`Manifest`].
pub fn manifest() -> Manifest {
    Manifest::from_toml(MANIFEST_TOML).expect(
        "org-evoframework-network-smb-server: embedded manifest must parse",
    )
}

fn plugin_crate_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .expect("CARGO_PKG_VERSION is valid semver")
}

/// The plugin singleton. Holds the internal runtime + the
/// load-state flag the request handler consults.
pub struct SmbServerPlugin {
    loaded: bool,
    runtime: Option<Arc<SambaServerRuntime>>,
}

impl SmbServerPlugin {
    /// New instance; call [`Plugin::load`] before handling requests.
    pub fn new() -> Self {
        Self {
            loaded: false,
            runtime: None,
        }
    }
}

impl Default for SmbServerPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for SmbServerPlugin {
    fn describe(&self) -> impl Future<Output = PluginDescription> + Send + '_ {
        async move {
            PluginDescription {
                identity: PluginIdentity {
                    name: PLUGIN_NAME.to_string(),
                    version: plugin_crate_version(),
                    contract: 1,
                },
                runtime_capabilities: RuntimeCapabilities {
                    request_types: SMB_SERVER_VERBS
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    accepts_custody: false,
                    flags: Default::default(),
                    course_correct_verbs: Vec::new(),
                },
                build_info: BuildInfo {
                    plugin_build: env!("CARGO_PKG_VERSION").to_string(),
                    sdk_version: evo_plugin_sdk::VERSION.to_string(),
                    rustc_version: None,
                    built_at: None,
                },
            }
        }
    }

    fn load<'a>(
        &'a mut self,
        ctx: &'a LoadContext,
    ) -> impl Future<Output = Result<(), PluginError>> + Send + 'a {
        async move {
            tracing::info!(
                plugin = PLUGIN_NAME,
                state_dir = %ctx.state_dir.display(),
                "network.smb-server plugin load"
            );

            std::fs::create_dir_all(&ctx.state_dir).map_err(|e| {
                PluginError::Permanent(format!(
                    "create state_dir {}: {e}",
                    ctx.state_dir.display()
                ))
            })?;

            // Credential-vault binding: prefer the framework
            // credential vault via LoadContext when populated —
            // that is the single credential substrate the
            // operator UI writes to via `credential_put`. When
            // the framework did not populate the vault handle,
            // install a placeholder fetcher so `add_user`
            // refuses with the distinct
            // `CredentialVaultUnavailable` error class rather
            // than silently returning `CredentialMissing` on
            // every operator gesture.
            let credentials: Arc<dyn SmbCredentialFetcher> =
                if let Some(vault) = ctx.credential_vault.as_ref() {
                    tracing::info!(
                        plugin = PLUGIN_NAME,
                        credential_fetcher = "vault",
                        "credential fetcher bound: framework vault"
                    );
                    Arc::new(VaultBackedSmbFetcher {
                        vault: Arc::clone(vault),
                    })
                } else {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        credential_fetcher = "unwired",
                        "credential fetcher bound: unwired placeholder \
                         (ctx.credential_vault=None) — SMB user_add will \
                         return CredentialVaultUnavailable until the \
                         framework populates the vault handle for this \
                         plugin"
                    );
                    Arc::new(NoSmbCredentialFetcher)
                };

            let rt = Arc::new(
                SambaServerRuntime::builder(&ctx.state_dir)
                    .map_err(|e| {
                        PluginError::Permanent(format!(
                            "network.smb-server runtime open failed: {e}"
                        ))
                    })?
                    .with_credentials(credentials)
                    .build(),
            );

            // Attach the plugin's subject-announcer handle so
            // the runtime republishes the singleton on every
            // apply / user_add / user_revoke transition.
            let announcer = Arc::clone(&ctx.subject_announcer);
            if let Err(e) = rt.attach_subject_publisher(announcer).await {
                // LOGGING.md §2: warn (recoverable — dispatch_verb
                // still executes handle-method calls; consumers
                // see the initial empty subject envelope only
                // until the next restart retries the attach path).
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "network.smb-server subject publisher attach failed; \
                     runtime continues without republishing until next \
                     restart"
                );
            }

            // Reconcile smb_users state against the samba passdb
            // FIRST — before the smb.conf reconcile — because
            // the smb.conf renderer projects the smb_users list
            // into the [<username>] share entries and any
            // downstream state read consumers see. Post-wipe
            // drift path: /var/lib/evo/plugins/.../smb_server.toml
            // is reset but /var/lib/samba/private/passdb.tdb +
            // NSS accounts survive; without this reconcile, a
            // pre-wipe SMB user is invisible in the UI (absent
            // from get_state / list_configured), and re-adding
            // them via the operator UI fails because
            // evo-smb-user-sync add refuses on the existing NSS
            // entry. reconcile_smb_users_from_passdb sweeps every
            // provisioned-shape passdb entry into state so
            // list_configured reflects reality. Best-effort —
            // failure logs at WARN, does not block admission.
            if let Err(e) = rt.reconcile_smb_users_from_passdb().await {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "network.smb-server reconcile-on-load: smb_users \
                     reconcile against passdb failed; state may lag \
                     until next admission"
                );
            }

            // Reconcile smb.conf on load. The invariant is
            // that `/etc/samba/smb.conf` on disk equals what the
            // current runtime's `apply()` would produce right
            // now, using the live OS hostname. Without this
            // step, a plugin upgrade that changes the renderer
            // (e.g. the netbios-name-follows-hostname fix)
            // leaves the previous binary's smb.conf on disk
            // until the operator gestures a Device-name change
            // — a class where the LAN identity silently drifts
            // from what the plugin now considers correct. This
            // reconcile runs for either persisted value. When
            // enabled it re-renders and restarts. When disabled
            // it re-renders and stops `smbd` — the daemon is
            // unit-enabled at the OS level, so a box that was
            // turned off would otherwise return from a reboot
            // serving the last conf written.
            //
            // A failure here does NOT block plugin admission —
            // the plugin's dispatch_verb surface must remain
            // reachable so the operator can inspect state and
            // retry. The failure is logged at WARN level and
            // the reactive subject's next envelope carries the
            // divergence via the on-disk-vs-runtime comparison
            // helper.
            let enabled_at_load = rt.get_state().await.enabled;
            match rt.reconcile_smb_conf_on_load().await {
                Ok(report) => {
                    tracing::info!(
                        plugin = PLUGIN_NAME,
                        enabled = enabled_at_load,
                        smbd_restarted = report.smbd_restarted,
                        "network.smb-server reconcile-on-load: re-rendered \
                         smb.conf with live hostname; smbd restarted when \
                         enabled, stopped when not"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        error = %e,
                        enabled = enabled_at_load,
                        "network.smb-server reconcile-on-load failed; \
                         smb.conf on disk may not match current hostname, \
                         and smbd may not match the persisted enabled \
                         state, until the operator gestures an apply"
                    );
                }
            }

            self.runtime = Some(rt);
            self.loaded = true;
            Ok(())
        }
    }

    fn unload(
        &mut self,
    ) -> impl Future<Output = Result<(), PluginError>> + Send + '_ {
        async move {
            self.runtime = None;
            self.loaded = false;
            Ok(())
        }
    }

    fn health_check(&self) -> impl Future<Output = HealthReport> + Send + '_ {
        async move {
            if self.loaded && self.runtime.is_some() {
                HealthReport::healthy()
            } else {
                HealthReport::unhealthy("network.smb-server plugin not loaded")
            }
        }
    }
}

impl Respondent for SmbServerPlugin {
    fn handle_request<'a>(
        &'a self,
        req: &'a Request,
    ) -> impl Future<Output = Result<Response, PluginError>> + Send + 'a {
        async move {
            let Some(rt) = self.runtime.as_ref() else {
                return Err(PluginError::Permanent(
                    "network.smb-server plugin not loaded".to_string(),
                ));
            };
            if req.is_past_deadline() {
                return Err(PluginError::Transient(
                    "request deadline already expired".to_string(),
                ));
            }
            let verb = req.request_type.as_str();
            if !is_smb_server_verb(verb) {
                return Err(PluginError::Permanent(format!(
                    "network.smb-server: unknown verb {verb:?}"
                )));
            }
            tracing::debug!(
                plugin = PLUGIN_NAME,
                verb,
                cid = req.correlation_id,
                scope = req.principal_scope.as_deref().unwrap_or("<none>"),
                has_step_up = req.has_step_up,
                "network.smb-server: dispatcher-authorised verb"
            );
            match rt.dispatch_verb(verb, &req.payload).await {
                Ok(bytes) => Ok(Response::for_request(req, bytes)),
                Err(e) => Err(verb_error_to_plugin_error(e)),
            }
        }
    }
}

fn verb_error_to_plugin_error(e: VerbDispatchError) -> PluginError {
    use evo_plugin_sdk::error_taxonomy::ErrorClass;
    use runtime::ApplyError;
    match e {
        VerbDispatchError::UnknownRequestType { .. }
        | VerbDispatchError::PayloadDecode { .. } => {
            PluginError::Permanent(e.to_string())
        }
        // Structured subclass propagation. The UI routes on
        // subclass strings — a bare Transient("...") collapses
        // to "refused: 400 Bad Request" on the wire and gives
        // no signal that would let the UI distinguish "already
        // exists" from "credentials write required" from
        // "vault unavailable" etc. Extend the match here as
        // more ApplyError variants earn distinct UI routes.
        VerbDispatchError::Apply(ApplyError::UserAlreadyExists {
            ref username,
        }) => PluginError::WithSubclass {
            class: ErrorClass::ContractViolation,
            subclass: "user_already_exists".into(),
            message: format!(
                "smb user {username:?} is already registered in plugin state \
                 with an OS-layer backing. To change the password, edit the \
                 user in place. To provision a different account under the \
                 same name, revoke first."
            ),
        },
        VerbDispatchError::Apply(ApplyError::CredentialMissing { ref key }) => {
            PluginError::WithSubclass {
                class: ErrorClass::Misconfiguration,
                subclass: "credential_missing".into(),
                message: format!(
                    "smb user add: credential vault has no entry for key \
                 {key:?} — persist the password via `credential_put` \
                 before dispatching `user_add`."
                ),
            }
        }
        VerbDispatchError::Apply(ApplyError::CredentialVaultUnavailable) => {
            PluginError::WithSubclass {
                class: ErrorClass::Misconfiguration,
                subclass: "credential_vault_unavailable".into(),
                message: e.to_string(),
            }
        }
        VerbDispatchError::Apply(ApplyError::BlockedUsername {
            ref username,
        }) => PluginError::WithSubclass {
            class: ErrorClass::ContractViolation,
            subclass: "blocked_username".into(),
            message: format!(
                "smb user add: username {username:?} is reserved by the \
                 plugin's blocklist (OS / steward / audio-plane identity). \
                 Pick a different name."
            ),
        },
        VerbDispatchError::Apply(_) => PluginError::Transient(e.to_string()),
        VerbDispatchError::ResponseSerialise { .. } => {
            PluginError::Permanent(e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `failure_mode` text of one capability intent in this
    /// plugin's privileges record.
    fn intent_failure_mode(id: &str) -> String {
        let record = include_str!("../privileges.yaml");
        let head = format!("  - id: {id}\n");
        let start = record
            .find(&head)
            .unwrap_or_else(|| panic!("no capability intent {id}"));
        record[start..]
            .lines()
            .skip(1)
            .take_while(|l| l.starts_with("    "))
            .find_map(|l| l.trim_start().strip_prefix("failure_mode: "))
            .unwrap_or_else(|| panic!("intent {id} has no failure_mode"))
            .to_string()
    }

    /// The error classes a failure_mode text names, as
    /// `PluginError::<class>`.
    fn claimed_classes(text: &str) -> Vec<&'static str> {
        ["Permanent", "Transient"]
            .into_iter()
            .filter(|c| text.contains(&format!("PluginError::{c}")))
            .collect()
    }

    fn class_of(e: runtime::ApplyError) -> &'static str {
        match verb_error_to_plugin_error(VerbDispatchError::Apply(e)) {
            PluginError::Transient(_) => "Transient",
            PluginError::Permanent(_) => "Permanent",
            _ => "other",
        }
    }

    /// The privileges record names the class the code returns when
    /// testparm, the restart or the user-sync wrapper cannot run or
    /// fails, not a harsher or softer one.
    #[test]
    fn the_privileges_record_names_the_class_the_code_returns() {
        use runtime::ApplyError;
        let cases = [
            (
                "smbd_config_validate",
                ApplyError::TestparmFailed {
                    exit_code: Some(1),
                    stderr: "x".to_string(),
                },
            ),
            (
                "smbd_restart",
                ApplyError::RestartFailed {
                    exit_code: Some(1),
                    stderr: "x".to_string(),
                },
            ),
            (
                "smb_user_provision",
                ApplyError::UserSyncFailed {
                    username: "u".to_string(),
                    exit_code: Some(1),
                    stderr: "x".to_string(),
                },
            ),
        ];
        for (id, err) in cases {
            let got = class_of(err);
            assert_eq!(got, "Transient", "{id}");
            assert_eq!(
                claimed_classes(&intent_failure_mode(id)),
                vec![got],
                "capability intent {id} names a class the code does not return"
            );
        }
        assert_eq!(
            class_of(ApplyError::SubprocessIo {
                detail: "x".to_string()
            }),
            "Transient"
        );
    }

    #[test]
    fn manifest_parses() {
        let _ = manifest();
    }

    #[test]
    fn manifest_declares_every_runtime_verb() {
        let m = manifest();
        let resp = m
            .capabilities
            .respondent
            .as_ref()
            .expect("respondent capabilities present");
        for v in SMB_SERVER_VERBS {
            assert!(
                resp.request_types.iter().any(|s| s == v),
                "manifest request_types missing {v:?}"
            );
        }
        assert_eq!(resp.request_types.len(), SMB_SERVER_VERBS.len());
    }

    #[test]
    fn manifest_target_names_the_networking_shares_shelf() {
        let m = manifest();
        assert_eq!(m.target.shelf, "networking.shares");
        assert_eq!(m.target.shape, 1);
    }

    #[test]
    fn the_mutating_verbs_gate_at_write_network_admin_in_both_manifests() {
        // A step-up declaration would demand a step-up session on
        // every call and put a password card on these writes at the
        // open household level. Both manifests: the bundle ships
        // manifest.oop.toml.
        use evo_plugin_sdk::manifest::VerbCapability;
        let oop = Manifest::from_toml(include_str!("../manifest.oop.toml"))
            .expect("manifest.oop.toml parses");
        for m in [manifest(), oop] {
            let resp = m.capabilities.respondent.expect("respondent");
            for verb in [
                "network.smb_server.apply",
                "network.smb_server.user_add",
                "network.smb_server.user_revoke",
            ] {
                assert!(
                    matches!(
                        resp.verb_capabilities.get(verb),
                        Some(VerbCapability::Write { scope }) if scope == "network_admin"
                    ),
                    "{verb}: {:?}",
                    resp.verb_capabilities.get(verb)
                );
            }
        }
    }
}
