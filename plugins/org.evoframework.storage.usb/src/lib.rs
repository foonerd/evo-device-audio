// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! # org-evoframework-storage-usb
//!
//! Framework-reference plugin that stocks the `storage.usb`
//! shelf. Owns udev-driven USB block-device enumeration,
//! six-way role classification (system-root / system-boot /
//! system-efi / system-swap / system-adjacent / removable),
//! stable-id derivation, mount lifecycle at
//! `/var/lib/evo/music/USB/<stable-id>/`, filesystem repair,
//! safe-remove, operator-alias persistence, and the reactive
//! `storage_usb_drives` subject the operator UI's Sources page
//! consumes.
//!
//! Step-2 skeleton: this crate lands the plugin admission
//! surface, the pure-function classifier with fixture tests,
//! the FS support matrix, and a working `storage.usb.list_drives`
//! verb that returns the live classifier output. The four
//! mutating verbs (`mount` / `safe_remove` /
//! `repair_filesystem` / `rename`) return a stable
//! not-implemented response until Steps 3-5 wire them in place;
//! the wrapper's argv shape stays stable across the roll-in so
//! bootstrap + sudoers grant do not churn.
//!
//! # Trust boundary
//!
//! Every mount / umount / fsck / eject invocation dispatches
//! through the narrow root-only wrapper at
//! `/usr/local/bin/evo-usb-mount`. The wrapper asks PID 1
//! (`systemd-mount --collect`) so the volume is in the host
//! mount namespace. NTFS attach uses `--type=ntfs-3g` (the
//! §2 option string is ntfs-3g, not kernel `ntfs3`). The
//! plugin does NOT hold raw sudo grants on the underlying
//! tools; the wrapper's argv allowlist (path allowlist for
//! mount targets + block-device allowlist for source
//! arguments) is the last-mile runtime enforcement.
//! The bootstrap installs the wrapper + sudoers drop-in at
//! install time (Step 1g).

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![allow(clippy::manual_async_fn)]

use std::future::Future;
use std::sync::Arc;

use evo_plugin_sdk::contract::{
    BuildInfo, HealthReport, LoadContext, Plugin, PluginDescription,
    PluginError, PluginIdentity, Request, Respondent, Response,
    RuntimeCapabilities,
};
use evo_plugin_sdk::Manifest;

pub mod aliases;
pub mod classifier;
pub mod fs_matrix;
pub mod runtime;
pub mod stable_id;

use runtime::{
    detect_service_uid_gid, is_storage_usb_verb, spawn_reconcile_task,
    StorageUsbRuntime, VerbDispatchError, DEFAULT_RECONCILE_CADENCE_MS,
    STORAGE_USB_VERBS,
};

/// Embedded manifest source.
pub const MANIFEST_TOML: &str = include_str!("../manifest.toml");

/// Plugin name (reverse-DNS); same as manifest and tests.
pub const PLUGIN_NAME: &str = "org.evoframework.storage.usb";

/// Parse the embedded [`Manifest`].
pub fn manifest() -> Manifest {
    Manifest::from_toml(MANIFEST_TOML)
        .expect("org-evoframework-storage-usb: embedded manifest must parse")
}

fn plugin_crate_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .expect("CARGO_PKG_VERSION is valid semver")
}

/// The plugin singleton. Holds the internal runtime + the
/// load-state flag + the periodic-reconciler join handle.
pub struct StorageUsbPlugin {
    loaded: bool,
    runtime: Option<Arc<StorageUsbRuntime>>,
    reconcile_task: Option<tokio::task::JoinHandle<()>>,
}

impl StorageUsbPlugin {
    /// New instance; call [`Plugin::load`] before handling requests.
    pub fn new() -> Self {
        Self {
            loaded: false,
            runtime: None,
            reconcile_task: None,
        }
    }
}

impl Default for StorageUsbPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for StorageUsbPlugin {
    fn describe(&self) -> impl Future<Output = PluginDescription> + Send + '_ {
        async move {
            PluginDescription {
                identity: PluginIdentity {
                    name: PLUGIN_NAME.to_string(),
                    version: plugin_crate_version(),
                    contract: 1,
                },
                runtime_capabilities: RuntimeCapabilities {
                    request_types: STORAGE_USB_VERBS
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
                "storage.usb plugin load"
            );

            // Ensure the state directory exists. The bootstrap
            // installer creates the top-level plugin state root
            // + credentials sub-dir at Step 1g with mode 0700
            // SERVICE_USER; the plugin itself creates the
            // `<state_dir>/` path passed by the LoadContext,
            // which is a per-instance sub-dir under the top-
            // level plugin root.
            std::fs::create_dir_all(&ctx.state_dir).map_err(|e| {
                PluginError::Permanent(format!(
                    "create state_dir {}: {e}",
                    ctx.state_dir.display()
                ))
            })?;

            // Resolve the steward's effective uid/gid for the
            // FS-matrix mount options. `detect_service_uid_gid`
            // reads /proc/self/status (this crate forbids
            // unsafe_code so we cannot call libc::geteuid
            // directly).
            let (service_uid, service_gid) =
                detect_service_uid_gid().map_err(|e| {
                    PluginError::Permanent(format!(
                        "storage.usb: failed to resolve steward uid/gid: {e}"
                    ))
                })?;
            // Root plugins do not need `sudo -n` wrapping; non-
            // root plugins need the narrow NOPASSWD drop-in the
            // distribution ships at `dist/sudoers.d/evo-storage-usb.in`.
            let needs_sudo = service_uid != 0;
            tracing::info!(
                plugin = PLUGIN_NAME,
                service_uid,
                service_gid,
                needs_sudo,
                "storage.usb: steward identity resolved"
            );

            let rt = Arc::new(StorageUsbRuntime::new(
                service_uid,
                service_gid,
                needs_sudo,
            ));

            // Load the alias store from
            // <state_dir>/state/aliases.toml. Missing file is a
            // fresh install with no operator renames; empty
            // store is fine and derivation ladder falls through
            // to fs_label / vendor+model / etc.
            match aliases::AliasStore::load(&ctx.state_dir) {
                Ok(store) => rt.attach_alias_store(Arc::new(store)),
                Err(e) => tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "aliases.toml load failed; running with empty alias store"
                ),
            }

            // Bind the framework's cross-plugin dispatcher.
            // Without it the runtime skips library.add_source
            // on mount transitions (in-process test harness
            // path). The steward's OOP wire adapter always
            // populates this in production.
            if let Some(dispatcher) = ctx.shelf_request_dispatcher.as_ref() {
                rt.attach_shelf_dispatcher(Arc::clone(dispatcher));
            } else {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    "shelf_request_dispatcher absent from LoadContext; \
                     library.add_source dispatch will be skipped"
                );
            }

            // Attach the subject announcer + emit the initial
            // (empty) envelope so subscribers seeing the seed
            // read state after the plugin's admission see a
            // well-formed shape.
            let announcer = Arc::clone(&ctx.subject_announcer);
            if let Err(e) = rt.attach_subject_publisher(announcer).await {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "subject publisher attach failed; runtime continues \
                     without republishing until next restart"
                );
            }

            // Spawn the periodic reconciler (5-second cadence).
            // Each tick re-runs the classifier + auto-mounts
            // new removable drives + republishes the subject.
            // The wrapper's `mount` action ensures idempotency
            // — repeat mount of a drive already at the target
            // path is a no-op at the OS layer.
            let reconcile_task = spawn_reconcile_task(
                Arc::clone(&rt),
                std::time::Duration::from_millis(DEFAULT_RECONCILE_CADENCE_MS),
            );

            self.runtime = Some(rt);
            self.reconcile_task = Some(reconcile_task);
            self.loaded = true;
            Ok(())
        }
    }

    fn unload(
        &mut self,
    ) -> impl Future<Output = Result<(), PluginError>> + Send + '_ {
        async move {
            // Abort the reconcile task so a reload cycle does
            // not leave two ticker loops racing on the same
            // in-memory registry.
            if let Some(h) = self.reconcile_task.take() {
                h.abort();
            }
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
                HealthReport::unhealthy("storage.usb plugin not loaded")
            }
        }
    }
}

impl Respondent for StorageUsbPlugin {
    fn handle_request<'a>(
        &'a self,
        req: &'a Request,
    ) -> impl Future<Output = Result<Response, PluginError>> + Send + 'a {
        async move {
            let Some(rt) = self.runtime.as_ref() else {
                return Err(PluginError::Permanent(
                    "storage.usb plugin not loaded".to_string(),
                ));
            };
            if req.is_past_deadline() {
                return Err(PluginError::Transient(
                    "request deadline already expired".to_string(),
                ));
            }
            let verb = req.request_type.as_str();
            if !is_storage_usb_verb(verb) {
                return Err(PluginError::Permanent(format!(
                    "storage.usb: unknown verb {verb:?}"
                )));
            }
            tracing::debug!(
                plugin = PLUGIN_NAME,
                verb,
                cid = req.correlation_id,
                scope = req.principal_scope.as_deref().unwrap_or("<none>"),
                has_step_up = req.has_step_up,
                "storage.usb: dispatcher-authorised verb"
            );
            match rt.dispatch_verb(verb, &req.payload).await {
                Ok(bytes) => Ok(Response::for_request(req, bytes)),
                Err(e) => Err(verb_error_to_plugin_error(e)),
            }
        }
    }
}

fn verb_error_to_plugin_error(e: VerbDispatchError) -> PluginError {
    match e {
        // Permanent — no plugin restart will help; operator input
        // (bad payload / unknown verb / oversized-vfat / unsupported-fs /
        // system-live refuse / adjacent-not-opted-in) needs to change.
        VerbDispatchError::UnknownRequestType { .. }
        | VerbDispatchError::ResponseSerialise { .. }
        | VerbDispatchError::NotImplemented { .. }
        | VerbDispatchError::PayloadDecode(_)
        | VerbDispatchError::MountRefused(_)
        | VerbDispatchError::SafeRemoveRefused(_)
        | VerbDispatchError::RepairRefused(_)
        | VerbDispatchError::RenameRefused(_) => {
            PluginError::Permanent(e.to_string())
        }
        // Transient — retry may succeed once the underlying
        // condition clears (device replug / wrapper subprocess
        // restart / classifier input reachable).
        VerbDispatchError::Classify(_)
        | VerbDispatchError::InputSource(_)
        | VerbDispatchError::SubprocessIo(_) => {
            PluginError::Transient(e.to_string())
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

    /// The privileges record names the classes the code returns: a
    /// wrapper or sudo that cannot be started, or a drive listing that
    /// cannot be read, is transient; a wrapper that runs and refuses
    /// is permanent.
    #[test]
    fn the_privileges_record_names_the_class_the_code_returns() {
        use crate::runtime::MountRefuseClass;
        assert_eq!(
            class_of(VerbDispatchError::SubprocessIo("x".to_string())),
            "Transient"
        );
        assert_eq!(
            class_of(VerbDispatchError::InputSource("x".to_string())),
            "Transient"
        );
        assert_eq!(
            class_of(VerbDispatchError::MountRefused(
                MountRefuseClass::MountSubprocessFailed {
                    stable_id: "s".to_string(),
                    exit_code: 1,
                    stderr: "x".to_string(),
                }
            )),
            "Permanent"
        );
        assert_eq!(
            claimed_classes(&intent_failure_mode(
                "block_mount_umount_fsck_eject"
            )),
            vec!["Permanent", "Transient"]
        );
        assert_eq!(
            claimed_classes(&intent_failure_mode("block_device_enumeration")),
            vec!["Transient"]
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
        for v in STORAGE_USB_VERBS {
            assert!(
                resp.request_types.iter().any(|s| s == v),
                "manifest request_types missing {v:?}"
            );
        }
        assert_eq!(resp.request_types.len(), STORAGE_USB_VERBS.len());
    }

    #[test]
    fn manifest_target_names_the_storage_usb_shelf() {
        let m = manifest();
        assert_eq!(m.target.shelf, "storage.usb");
        assert_eq!(m.target.shape, 1);
    }

    #[test]
    fn safe_remove_rides_the_household_network_door() {
        // Every mutating USB verb rides the household network
        // door at write rank, as the share verbs do: the
        // household policy, not a per-call password, is what
        // guards it. A step-up declaration would demand a
        // step-up session on every call and put a password
        // card on USB Remove at the open level. Glass library
        // Remove nests as plugin-system, which holds
        // network_admin. storage_admin is not a granted scope.
        // Both manifests: the bundle ships manifest.oop.toml.
        use evo_plugin_sdk::manifest::VerbCapability;
        let oop = Manifest::from_toml(include_str!("../manifest.oop.toml"))
            .expect("manifest.oop.toml parses");
        for m in [manifest(), oop] {
            let caps = &m
                .capabilities
                .respondent
                .as_ref()
                .expect("respondent")
                .verb_capabilities;
            for verb in [
                "storage.usb.safe_remove",
                "storage.usb.mount",
                "storage.usb.repair_filesystem",
                "storage.usb.rename",
            ] {
                assert!(
                    matches!(
                        caps.get(verb),
                        Some(VerbCapability::Write { scope }) if scope == "network_admin"
                    ),
                    "{verb} must stay household-gated: {:?}",
                    caps.get(verb)
                );
            }
        }
    }
}
