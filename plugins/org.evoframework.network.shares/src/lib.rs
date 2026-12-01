// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! # org-evoframework-network-shares
//!
//! Framework-reference plugin that stocks the share-management +
//! discovery verb subset on the `networking.shares` shelf. Owns
//! the persisted share record set, the CIFS dialect probe, NFS
//! mount, LAN discovery via `avahi-browse` + `smbclient`, mount
//! lifecycle (boot-mount + periodic remount + 5-min discovery
//! cadence), and the reactive subjects the operator UI's shares
//! surface consumes:
//!
//! - `system_network_shares_configured` (singleton)
//! - `system_network_shares_discovered` (singleton)
//! - `network_share_state` (per-share instance)
//!
//! Sibling plugin `org.evoframework.network.smb-server` stocks
//! the SMB-server verb subset on the same shelf; the framework's
//! multi-occupant router partitions verbs across the two.
//!
//! ## What this plugin does
//!
//! On [`Plugin::load`] the plugin opens (or creates)
//! `<state_dir>/network_shares.toml`, attaches its
//! `LoadContext.subject_announcer` handle to the internal
//! [`runtime::NetworkSharesRuntime`], and spawns three
//! background tasks:
//!
//! 1. `boot_mount_all` — walks every persisted share and
//!    attempts an initial mount. Runs as a detached task so
//!    slow CIFS probe ladders on unreachable NAS never gate
//!    plugin readiness.
//! 2. Remount task — retries any share currently in `Failed`
//!    or `Unmounted` on a 5-min cadence.
//! 3. Discovery task — refreshes the LAN NAS inventory via
//!    `avahi-browse` + per-host `smbclient` on a 5-min cadence.
//!
//! On [`Respondent::handle_request`] the plugin routes the
//! `request_type` through [`runtime::NetworkSharesRuntime::dispatch_verb`]
//! which handles every declared verb (add / edit / remove /
//! mount / unmount / discovery.refresh + the three read verbs
//! list_configured / discovery.list / get_state).
//!
//! ## Sudoers grant
//!
//! Mount + umount + avahi-browse + smbclient are invoked under
//! the narrow `EVO_NETWORK_SHARES_MOUNT` +
//! `EVO_NETWORK_SHARES_DISCOVERY` Cmnd_Aliases shipped in
//! `dist/sudoers.d/evo-network-shares.in`. The distribution's
//! bootstrap script renders + installs the drop-in at mode
//! 0440 root:root.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![allow(clippy::manual_async_fn)]

use std::future::Future;
use std::sync::Arc;

use evo_plugin_sdk::contract::{
    BuildInfo, ExternalAddressing, HealthReport, LoadContext, Plugin,
    PluginDescription, PluginError, PluginIdentity, Request, Respondent,
    Response, RuntimeCapabilities,
};
use evo_plugin_sdk::Manifest;

pub mod runtime;

use runtime::{
    is_network_shares_verb, spawn_discovery_task, spawn_remount_task,
    spawn_unreachable_poll_task, NetworkSharesRuntime, VerbDispatchError,
    DEFAULT_DISCOVERY_CADENCE_MS, DEFAULT_REMOUNT_CADENCE_MS,
    DEFAULT_UNREACHABLE_POLL_MS, NETWORK_SHARES_VERBS,
};

/// Embedded manifest source.
pub const MANIFEST_TOML: &str = include_str!("../manifest.toml");

/// Plugin name (reverse-DNS); same as manifest and tests.
pub const PLUGIN_NAME: &str = "org.evoframework.network.shares";

/// External addressing of the connectivity subject the network
/// plugin publishes. Kept as literals rather than a code
/// dependency on that plugin's crate: this is a published
/// contract between two plugins on the same device, and taking a
/// build-graph dependency for two strings would buy nothing.
const CONNECTIVITY_SCHEME: &str = "evo.networking.link";
const CONNECTIVITY_VALUE: &str = "connectivity";

/// Does this connectivity-subject state mean the device can reach
/// a NAS on its own LAN?
///
/// `carrier` only, and deliberately so on both sides.
///
/// Not `internet_reachable`: a NAS on the same LAN needs a local
/// link, not a route out, and gating on a probe verdict would
/// strand a perfectly good share behind a captive portal or a DNS
/// failure.
///
/// Not `ip_address` either, however much an address is the
/// honest definition of L3. The network plugin publishes that
/// field as `None` unconditionally — the rtnetlink address read
/// that would fill it has not landed — so requiring it would mean
/// boot-mount never runs on any device at all. `carrier` is the
/// field that carries real information today: it is the
/// supervisor's uplink verdict, ethernet carrier or wifi
/// associated. When the address read lands, this predicate is
/// where it joins.
pub(crate) fn l3_from_connectivity_state(state: &serde_json::Value) -> bool {
    state
        .get("carrier")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Build the L3 gate boot-mount waits on.
///
/// A missing handle, an unresolvable subject, or a state nobody
/// has published yet all read as "not yet", so boot-mount waits
/// rather than charging at a link that may not be there. The wait
/// is bounded, so a device where the network plugin is absent
/// entirely gives up and leaves the shares to the remount pass.
fn connectivity_l3_gate(ctx: &LoadContext) -> runtime::L3Gate {
    let querier = ctx.subject_querier.clone();
    let states = ctx.subject_state_subscriber.clone();
    Arc::new(move || {
        let querier = querier.clone();
        let states = states.clone();
        Box::pin(async move {
            let (Some(querier), Some(states)) = (querier, states) else {
                return false;
            };
            let addressing = ExternalAddressing {
                scheme: CONNECTIVITY_SCHEME.to_string(),
                value: CONNECTIVITY_VALUE.to_string(),
            };
            let Ok(Some(canonical_id)) =
                querier.resolve_addressing(addressing).await
            else {
                return false;
            };
            let Ok(Some(state)) = states.current_state(canonical_id).await
            else {
                return false;
            };
            l3_from_connectivity_state(&state)
        })
    })
}

/// Parse the embedded [`Manifest`].
pub fn manifest() -> Manifest {
    Manifest::from_toml(MANIFEST_TOML)
        .expect("org-evoframework-network-shares: embedded manifest must parse")
}

fn plugin_crate_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .expect("CARGO_PKG_VERSION is valid semver")
}

/// The plugin singleton. Holds the internal runtime + the
/// background-task join handles so shutdown can abort them.
pub struct NetworkSharesPlugin {
    loaded: bool,
    runtime: Option<Arc<NetworkSharesRuntime>>,
    remount_task: Option<tokio::task::JoinHandle<()>>,
    unreachable_poll_task: Option<tokio::task::JoinHandle<()>>,
    discovery_task: Option<tokio::task::JoinHandle<()>>,
    boot_mount_task: Option<tokio::task::JoinHandle<()>>,
}

impl NetworkSharesPlugin {
    /// New instance; call [`Plugin::load`] before handling requests.
    pub fn new() -> Self {
        Self {
            loaded: false,
            runtime: None,
            remount_task: None,
            unreachable_poll_task: None,
            discovery_task: None,
            boot_mount_task: None,
        }
    }
}

impl Default for NetworkSharesPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for NetworkSharesPlugin {
    fn describe(&self) -> impl Future<Output = PluginDescription> + Send + '_ {
        async move {
            PluginDescription {
                identity: PluginIdentity {
                    name: PLUGIN_NAME.to_string(),
                    version: plugin_crate_version(),
                    contract: 1,
                },
                runtime_capabilities: RuntimeCapabilities {
                    request_types: NETWORK_SHARES_VERBS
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
                "network.shares plugin load"
            );

            // Ensure the state directory exists before the
            // runtime tries to open its TOML file.
            std::fs::create_dir_all(&ctx.state_dir).map_err(|e| {
                PluginError::Permanent(format!(
                    "create state_dir {}: {e}",
                    ctx.state_dir.display()
                ))
            })?;

            // The mount root at `NAS_MOUNT_ROOT` is provisioned by
            // the distribution installer per the four-primitive
            // install/reset contract (Primitive 1 post-condition:
            // `/var/lib/evo/music/{INTERNAL,USB,NAS}` exists with
            // the documented owner + mode). The plugin never
            // creates it. If the mount verb runs before the
            // installer has provisioned the tree, the mount helper
            // surfaces the missing-directory error with the
            // per-verb failure_mode.

            // Open the runtime against the plugin's state_dir
            // via the builder so we can wire the credential
            // store. No user-interaction handle is wired: this
            // plugin raises no password card, and a UserPassword
            // share mounts from what the Add / Edit dialog
            // already stocked. Guest shares need neither.
            //
            // Credential-store binding: prefer the framework
            // credential vault via LoadContext when populated (single
            // credential substrate across every plugin), else fall
            // back to the file-backed store (compatibility path for
            // stewards that predate the vault wiring). A one-shot
            // migration re-writes any pre-substrate plaintext files
            // sitting under `credentials_dir` into the vault before
            // the runtime opens so no share loses its stored
            // password across the substrate transition.
            let credential_store: Arc<dyn crate::runtime::CredentialStore> =
                if let Some(vault) = ctx.credential_vault.as_ref() {
                    if let Err(e) =
                        crate::runtime::migrate_plaintext_credentials_into_vault(
                            &ctx.credentials_dir,
                            Arc::clone(vault),
                        )
                        .await
                    {
                        tracing::warn!(
                            plugin = crate::PLUGIN_NAME,
                            error = %e,
                            "credential migration into vault failed; \
                             continuing with vault-only store"
                        );
                    }
                    tracing::info!(
                        plugin = crate::PLUGIN_NAME,
                        credential_store = "vault",
                        "credential store bound: framework vault \
                         (single-substrate path)"
                    );
                    Arc::new(crate::runtime::VaultCredentialStore::new(
                        Arc::clone(vault),
                    ))
                } else {
                    tracing::warn!(
                        plugin = crate::PLUGIN_NAME,
                        credential_store = "file-fallback",
                        credentials_dir = %ctx.credentials_dir.display(),
                        "credential store bound: file fallback \
                         (ctx.credential_vault=None). This is the pre-vault- \
                         substrate path and should not fire on a current \
                         steward — indicates the framework did not populate \
                         the vault handle for this plugin. Operator secrets \
                         end up on disk under credentials_dir, not in the \
                         framework vault."
                    );
                    Arc::new(crate::runtime::FileCredentialStore::new(
                        ctx.credentials_dir.clone(),
                    ))
                };
            // Detect effective UID so we know whether the mount
            // helper needs `sudo -n` wrapping. Root plugins call
            // `mount` directly; non-root plugins need the
            // narrow NOPASSWD sudoers drop-in the distribution
            // ships at `dist/sudoers.d/evo-network-shares.in`.
            // Read from `/proc/self/status` because the crate
            // forbids `unsafe_code` (which rules out
            // `libc::geteuid` directly) and does not carry
            // `rustix` / `nix` as a dependency.
            let needs_sudo = std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| {
                    s.lines().find(|l| l.starts_with("Uid:")).and_then(|l| {
                        l.split_whitespace()
                            .nth(2)
                            .and_then(|effective| effective.parse::<u32>().ok())
                    })
                })
                .map(|euid| euid != 0)
                .unwrap_or(true);
            let rt = Arc::new(
                NetworkSharesRuntime::builder(&ctx.state_dir)
                    .map_err(|e| {
                        PluginError::Permanent(format!(
                            "network.shares runtime open failed: {e}"
                        ))
                    })?
                    .with_credential_store(credential_store)
                    .with_sudo_wrapping(needs_sudo)
                    .with_l3_gate(connectivity_l3_gate(ctx))
                    // Installed here, not defaulted in the builder,
                    // so a unit suite never opens a socket. The L3
                    // gate is wired the same way for the same
                    // reason.
                    .with_host_reachable(std::sync::Arc::new(
                        crate::runtime::default_host_reachable,
                    ))
                    .build(),
            );

            // Attach the plugin's subject-announcer handle so
            // the runtime republishes the three subjects on
            // every CRUD / mount / discovery transition.
            let announcer = Arc::clone(&ctx.subject_announcer);
            if let Err(e) = rt.attach_subject_publisher(announcer).await {
                // LOGGING.md §2: warn (recoverable — dispatch_verb
                // still executes handle-method calls; consumers
                // see the initial empty subject envelope only
                // until the next restart retries the attach path).
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "network.shares subject publisher attach failed; \
                     runtime continues without republishing until next \
                     restart"
                );
            }

            // Boot-mount fires as a detached task so slow probe
            // ladders on unreachable NAS never gate plugin
            // readiness. Per-share state transitions publish on
            // the subject substrate as they complete.
            let boot_rt = Arc::clone(&rt);
            self.boot_mount_task = Some(tokio::spawn(async move {
                let report = boot_rt.boot_mount_all().await;
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    mounted = report.success_count(),
                    failed = report.failure_count(),
                    total = report.outcomes.len(),
                    "network.shares boot-mount sweep complete"
                );
            }));

            self.remount_task = Some(spawn_remount_task(
                Arc::clone(&rt),
                std::time::Duration::from_millis(DEFAULT_REMOUNT_CADENCE_MS),
            ));
            // Shares waiting on an unanswered host get their own
            // short cadence. The remount task above keeps the
            // 5-minute interval for every other failure class, so
            // a dialect failure is not re-attempted every 5 s.
            self.unreachable_poll_task = Some(spawn_unreachable_poll_task(
                Arc::clone(&rt),
                std::time::Duration::from_millis(DEFAULT_UNREACHABLE_POLL_MS),
            ));
            self.discovery_task = Some(spawn_discovery_task(
                Arc::clone(&rt),
                std::time::Duration::from_millis(DEFAULT_DISCOVERY_CADENCE_MS),
            ));

            self.runtime = Some(rt);
            self.loaded = true;
            Ok(())
        }
    }

    fn unload(
        &mut self,
    ) -> impl Future<Output = Result<(), PluginError>> + Send + '_ {
        async move {
            // Abort background tasks so a reload cycle does not
            // leave two remount + discovery loops racing on the
            // same state file.
            if let Some(h) = self.boot_mount_task.take() {
                h.abort();
            }
            if let Some(h) = self.remount_task.take() {
                h.abort();
            }
            if let Some(h) = self.unreachable_poll_task.take() {
                h.abort();
            }
            if let Some(h) = self.discovery_task.take() {
                h.abort();
            }
            // Drop the runtime so its background tasks (which
            // hold Weak references) observe drop and exit.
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
                HealthReport::unhealthy("network.shares plugin not loaded")
            }
        }
    }
}

impl Respondent for NetworkSharesPlugin {
    fn handle_request<'a>(
        &'a self,
        req: &'a Request,
    ) -> impl Future<Output = Result<Response, PluginError>> + Send + 'a {
        async move {
            let Some(rt) = self.runtime.as_ref() else {
                return Err(PluginError::Permanent(
                    "network.shares plugin not loaded".to_string(),
                ));
            };
            if req.is_past_deadline() {
                return Err(PluginError::Transient(
                    "request deadline already expired".to_string(),
                ));
            }
            let verb = req.request_type.as_str();
            if !is_network_shares_verb(verb) {
                return Err(PluginError::Permanent(format!(
                    "network.shares: unknown verb {verb:?}"
                )));
            }
            tracing::debug!(
                plugin = PLUGIN_NAME,
                verb,
                cid = req.correlation_id,
                scope = req.principal_scope.as_deref().unwrap_or("<none>"),
                has_step_up = req.has_step_up,
                "network.shares: dispatcher-authorised verb"
            );
            match rt.dispatch_verb(verb, &req.payload).await {
                Ok(bytes) => Ok(Response::for_request(req, bytes)),
                Err(e) => Err(verb_error_to_plugin_error(e)),
            }
        }
    }
}

fn verb_error_to_plugin_error(e: VerbDispatchError) -> PluginError {
    use crate::runtime::MountError;
    use evo_plugin_sdk::error_taxonomy::ErrorClass;
    match e {
        VerbDispatchError::UnknownRequestType { .. }
        | VerbDispatchError::PayloadDecode { .. }
        | VerbDispatchError::Persistence(_) => {
            PluginError::Permanent(e.to_string())
        }
        // CredentialMissing: carry the distinct subclass end-to-
        // end through the plugin error chain. Message is the
        // plugin's clean operator-authoritative text — the
        // framework's plugin_error_to_wire_error will surface it
        // unwrapped, no nested "transient error: verb execution
        // failed (mount):" prefix stack.
        //
        // Permission-denied rather than transient: no amount of
        // retrying supplies a secret. The operator stocks it in
        // the Add / Edit dialog and then connects.
        VerbDispatchError::Mount(MountError::CredentialMissing { key }) => {
            PluginError::WithSubclass {
                class: ErrorClass::PermissionDenied,
                subclass: "credential_missing".into(),
                message: format!(
                    "network.share mutation refused: no password is \
                     stored for credential key {key}. Add the \
                     password on the share's Edit dialog, then \
                     connect."
                ),
            }
        }
        // Busy: the unmount was refused because something still
        // holds the mount. Retrying can succeed once the holder
        // lets go, so the class stays Transient, but the subclass
        // lets a surface say "in use" instead of a generic
        // failure, and the message names the holders when the
        // kernel could. The record is kept (see Remove), so the
        // operator can retry or use Force.
        VerbDispatchError::Mount(MountError::Busy { holders, .. }) => {
            let held = if holders.is_empty() {
                String::new()
            } else {
                format!(" It is held by {}.", holders.join(", "))
            };
            PluginError::WithSubclass {
                class: ErrorClass::Transient,
                subclass: "share_busy".into(),
                message: format!(
                    "network.share unmount refused: the share is in \
                     use and was not unmounted.{held} Stop what is \
                     using it and try again, or use Force."
                ),
            }
        }
        VerbDispatchError::Mount(_) => PluginError::Transient(e.to_string()),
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

    fn class_of(e: VerbDispatchError) -> &'static str {
        match verb_error_to_plugin_error(e) {
            PluginError::Transient(_) => "Transient",
            PluginError::Permanent(_) => "Permanent",
            _ => "other",
        }
    }

    /// The privileges record names the class the code returns when a
    /// mount helper cannot be started or a mount fails, not a harsher
    /// or softer one.
    #[test]
    fn the_privileges_record_names_the_class_the_code_returns() {
        use crate::runtime::MountError;
        let got = class_of(VerbDispatchError::Mount(MountError::SubprocessIo(
            "x".to_string(),
        )));
        assert_eq!(got, "Transient");
        for id in ["cifs_mount", "nfs_mount", "avahi_browse"] {
            assert_eq!(
                claimed_classes(&intent_failure_mode(id)),
                vec![got],
                "capability intent {id} names a class the code does not return"
            );
        }
    }

    /// The connectivity subject as the network plugin actually
    /// publishes it today: `carrier` carries the uplink verdict,
    /// `ip_address` is unconditionally null because the rtnetlink
    /// address read has not landed.
    ///
    /// Requiring an address here would mean boot-mount never runs
    /// on any device — which is exactly the bug this pins.
    #[test]
    fn l3_is_up_on_the_shape_the_network_plugin_publishes_today() {
        let state = serde_json::json!({
            "interface_up": true,
            "carrier": true,
            "ip_address": null,
            "default_gateway": null,
            "dns_resolves": false,
            "internet_reachable": null,
            "source": "rtnetlink",
        });
        assert!(
            l3_from_connectivity_state(&state),
            "a device with a live uplink and the stubbed address \
             field must read as up"
        );
    }

    #[test]
    fn l3_is_down_without_carrier() {
        let state = serde_json::json!({
            "interface_up": false,
            "carrier": false,
            "ip_address": null,
        });
        assert!(!l3_from_connectivity_state(&state));
    }

    #[test]
    fn l3_is_down_when_the_state_says_nothing_useful() {
        // Boot-default state, and a malformed one. Both mean
        // "not yet", so boot-mount waits rather than charging.
        assert!(!l3_from_connectivity_state(&serde_json::json!({})));
        assert!(!l3_from_connectivity_state(
            &serde_json::json!({ "carrier": "yes" })
        ));
    }

    #[test]
    fn l3_ignores_internet_reachability() {
        // A device behind a captive portal, or with no route out,
        // still has every share on its own LAN.
        let state = serde_json::json!({
            "carrier": true,
            "ip_address": null,
            "internet_reachable": false,
            "dns_resolves": false,
        });
        assert!(l3_from_connectivity_state(&state));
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
        for v in NETWORK_SHARES_VERBS {
            assert!(
                resp.request_types.iter().any(|s| s == v),
                "manifest request_types missing {v:?}"
            );
        }
        assert_eq!(resp.request_types.len(), NETWORK_SHARES_VERBS.len());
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
                "network.share.add",
                "network.share.edit",
                "network.share.remove",
                "network.share.mount",
                "network.share.unmount",
                "network.discovery.refresh",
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

    /// A busy unmount is a refusal the operator can act on, not a
    /// bare transient: it carries its own subclass so a surface can
    /// say "in use" instead of a generic failure, and the message
    /// names whatever held the mount.
    #[test]
    fn a_busy_unmount_carries_the_share_busy_subclass() {
        use crate::runtime::{MountError, ShareId};
        use evo_plugin_sdk::error_taxonomy::ErrorClass;
        let busy = MountError::Busy {
            id: ShareId("s1".to_string()),
            holders: vec!["47479:plugin.bin".to_string()],
        };
        match verb_error_to_plugin_error(VerbDispatchError::Mount(busy)) {
            PluginError::WithSubclass {
                class,
                subclass,
                message,
            } => {
                assert_eq!(class, ErrorClass::Transient);
                assert_eq!(subclass, "share_busy");
                assert!(message.contains("47479:plugin.bin"), "{message}");
                assert!(message.contains("in use"), "{message}");
            }
            other => panic!("expected WithSubclass, got {other:?}"),
        }
        let blind = MountError::Busy {
            id: ShareId("s1".to_string()),
            holders: Vec::new(),
        };
        match verb_error_to_plugin_error(VerbDispatchError::Mount(blind)) {
            PluginError::WithSubclass {
                subclass, message, ..
            } => {
                assert_eq!(subclass, "share_busy");
                assert!(!message.contains("held by"), "{message}");
            }
            other => panic!("expected WithSubclass, got {other:?}"),
        }
    }
}
