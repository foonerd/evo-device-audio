// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! # org-evoframework-receiver-bluetooth
//!
//! The device as a Bluetooth audio sink. The plugin owns the sink: it
//! registers an A2DP sink endpoint with the platform's Bluetooth stack over
//! the system message bus, registers a pairing agent for as long as a pairing
//! window is open, owns the paired-device list, and publishes honest state. There is no separate
//! Bluetooth audio daemon, and nothing here speaks to the player except
//! through the `playback.mpd` plugin's verbs.
//!
//! Default **disabled**: nothing is registered and the adapter is neither
//! discoverable nor pairable until an operator enables it. Enabling alone lets
//! already-paired devices connect; it does not make the device visible. Only
//! an explicit, bounded pairing window does that, and the pairing agent exists
//! only inside it: the stack makes the adapter pairable whenever a default
//! agent is registered, so an agent that outlived the window would leave the
//! device open to pairing. Enabling, disabling and the
//! pairing verbs are write verbs under `network_admin`; reading the state
//! needs no scope. The state is published on the `audio_receiver_bluetooth`
//! subject. No link key is ever part of the state, a log line or an error.
//!
//! A source that starts playing is taken only once everything that can refuse
//! has agreed: the Loopback device opens and the player takes the capture.
//! The audio is decoded in process (SBC), a 48 kHz stream is converted to
//! the player's 44.1 kHz, and it plays through the local player like any
//! other queue item. What the phone says over AVRCP is carried across: its
//! volume moves the player's, the track it names is what the capture shows,
//! and the player's own controls (play, pause, next, previous) are sent back
//! to the phone by the `control` verb.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::future::Future;
use std::sync::Arc;

use evo_plugin_sdk::contract::{
    BuildInfo, HealthReport, LoadContext, Plugin, PluginDescription,
    PluginError, PluginIdentity, Request, Respondent, Response,
    RuntimeCapabilities,
};
use evo_plugin_sdk::Manifest;

pub mod bluez;
pub mod dbus;
pub mod elastic;
pub mod pipeline;
pub mod player;
pub mod policy;
pub mod resample;
pub mod rtp;
pub mod runtime;
pub mod sink;
pub mod state;
pub mod stream;
#[cfg(test)]
mod testdata;

use runtime::{is_verb, BluetoothRuntime, RuntimeConfig, VerbError, VERBS};

/// Embedded manifest source.
pub const MANIFEST_TOML: &str = include_str!("../manifest.toml");

/// Plugin name (reverse-DNS); same as the manifest.
pub const PLUGIN_NAME: &str = "org.evoframework.receiver.bluetooth";

/// Parse the embedded [`Manifest`].
pub fn manifest() -> Manifest {
    Manifest::from_toml(MANIFEST_TOML).unwrap_or_else(|e| {
        panic!("org-evoframework-receiver-bluetooth: embedded manifest: {e}")
    })
}

fn plugin_crate_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .unwrap_or_else(|_| semver::Version::new(0, 0, 0))
}

/// The plugin singleton.
pub struct ReceiverBluetoothPlugin {
    runtime: Option<Arc<BluetoothRuntime>>,
}

impl ReceiverBluetoothPlugin {
    /// New instance; call [`Plugin::load`] before handling requests.
    pub fn new() -> Self {
        Self { runtime: None }
    }
}

impl Default for ReceiverBluetoothPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ReceiverBluetoothPlugin {
    fn describe(&self) -> impl Future<Output = PluginDescription> + Send + '_ {
        async move {
            PluginDescription {
                identity: PluginIdentity {
                    name: PLUGIN_NAME.to_string(),
                    version: plugin_crate_version(),
                    contract: 1,
                },
                runtime_capabilities: RuntimeCapabilities {
                    request_types: VERBS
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
            std::fs::create_dir_all(&ctx.state_dir).map_err(|e| {
                PluginError::Permanent(format!(
                    "create {}: {e}",
                    ctx.state_dir.display()
                ))
            })?;
            // The player is `playback.mpd`, reached by its verbs. Without the
            // peer dispatcher no stream is taken, so a phone is never
            // connected to a sink that then plays nothing.
            let player: Arc<dyn player::Player> = match ctx
                .shelf_request_dispatcher
                .clone()
            {
                Some(d) => Arc::new(player::PeerPlayer::new(d)),
                None => {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        "no shelf request dispatcher in the load context; streams are left \
                         unacquired until the steward provides one"
                    );
                    Arc::new(player::NoPlayer)
                }
            };
            let rt = Arc::new(BluetoothRuntime::open(
                &ctx.state_dir,
                RuntimeConfig::production(),
                Arc::new(dbus::SystemConnector),
                stream::Audio {
                    player,
                    pcm: sink::production_opener(),
                },
            ));
            if let Err(e) = rt
                .attach_subject_publisher(Arc::clone(&ctx.subject_announcer))
                .await
            {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "receiver.bluetooth subject publisher attach failed; the state is still served by get_state"
                );
            }
            // A persisted "on" brings the receiver back, with the adapter
            // closed. A failure is shown as a degraded state, not a failed load.
            rt.reconcile_on_load().await;
            self.runtime = Some(rt);
            Ok(())
        }
    }

    fn unload(
        &mut self,
    ) -> impl Future<Output = Result<(), PluginError>> + Send + '_ {
        async move {
            if let Some(rt) = self.runtime.take() {
                rt.shutdown().await;
            }
            Ok(())
        }
    }

    fn health_check(&self) -> impl Future<Output = HealthReport> + Send + '_ {
        async move {
            if self.runtime.is_some() {
                HealthReport::healthy()
            } else {
                HealthReport::unhealthy("receiver.bluetooth plugin not loaded")
            }
        }
    }
}

impl Respondent for ReceiverBluetoothPlugin {
    fn handle_request<'a>(
        &'a self,
        req: &'a Request,
    ) -> impl Future<Output = Result<Response, PluginError>> + Send + 'a {
        async move {
            let Some(rt) = self.runtime.as_ref() else {
                return Err(PluginError::Permanent(
                    "receiver.bluetooth plugin not loaded".to_string(),
                ));
            };
            if req.is_past_deadline() {
                return Err(PluginError::Transient(
                    "request deadline already expired".to_string(),
                ));
            }
            let verb = req.request_type.as_str();
            if !is_verb(verb) {
                return Err(PluginError::Permanent(format!(
                    "receiver.bluetooth: unknown verb {verb:?}"
                )));
            }
            match rt.dispatch_verb(verb, &req.payload).await {
                Ok(bytes) => Ok(Response::for_request(req, bytes)),
                Err(VerbError::Unknown(v)) => Err(PluginError::Permanent(
                    format!("receiver.bluetooth: unknown verb {v:?}"),
                )),
                Err(VerbError::Invalid(why)) => Err(PluginError::Permanent(
                    format!("receiver.bluetooth: {why}"),
                )),
                Err(e) => Err(PluginError::Transient(e.to_string())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evo_plugin_sdk::manifest::VerbCapability;

    #[test]
    fn both_manifests_declare_the_same_verbs_and_gate_writes_at_write_rank() {
        let oop = Manifest::from_toml(include_str!("../manifest.oop.toml"))
            .expect("manifest.oop.toml parses");
        for m in [manifest(), oop] {
            let resp = m.capabilities.respondent.expect("respondent");
            assert_eq!(resp.request_types.len(), VERBS.len());
            for verb in VERBS {
                assert!(
                    resp.request_types.iter().any(|v| v == verb),
                    "{verb} is declared"
                );
            }
            assert!(matches!(
                resp.verb_capabilities.get("receiver.bluetooth.get_state"),
                Some(VerbCapability::None)
            ));
            let operated_from_the_player = [
                "control",
                "set_volume",
                "seek",
                "list_items",
                "open_folder",
                "play_item",
            ];
            for verb in operated_from_the_player {
                let verb = format!("receiver.bluetooth.{verb}");
                assert!(
                    matches!(
                        resp.verb_capabilities.get(&verb),
                        Some(VerbCapability::None)
                    ),
                    "{verb} carries no scope, as the player's own transport verbs"
                );
            }
            for verb in VERBS.iter().filter(|v| {
                !v.ends_with("get_state")
                    && !operated_from_the_player
                        .iter()
                        .any(|o| v.ends_with(&format!(".{o}")))
            }) {
                assert!(
                    matches!(
                        resp.verb_capabilities.get(*verb),
                        Some(VerbCapability::Write { scope }) if scope == "network_admin"
                    ),
                    "{verb}: {:?}",
                    resp.verb_capabilities.get(*verb)
                );
            }
        }
    }

    #[test]
    fn the_receiver_declares_no_outbound_network() {
        assert!(!manifest().prerequisites.outbound_network);
    }

    #[test]
    fn the_manifest_version_is_the_crate_version() {
        assert_eq!(
            manifest().plugin.version.to_string(),
            env!("CARGO_PKG_VERSION")
        );
        let oop =
            Manifest::from_toml(include_str!("../manifest.oop.toml")).unwrap();
        assert_eq!(oop.plugin.version.to_string(), env!("CARGO_PKG_VERSION"));
    }
}
