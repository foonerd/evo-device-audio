// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0

//! # org-evoframework-multiroom-evo-native
//!
//! evo-native multi-room audio-frame fan-out plugin.
//!
//! Bridges the local audio chain to the framework's
//! audio-plane TCP transport. The plugin operates in one of
//! three roles selected via its TOML config:
//!
//! - `role = "source"` — emit audio frames out to receivers
//!   via [`evo_plugin_sdk::contract::audio_plane::AudioPlaneHandle::fan_out_audio_frame`].
//!   Two source modes:
//!   - Capture mode (`source_pcm = "<alsa-pcm-name>"`, with
//!     the `alsa-substrate` Cargo feature on): the plugin
//!     opens the named ALSA capture PCM and reads
//!     `pcm_s16_le` / 48000 Hz / stereo in 20 ms chunks,
//!     emitting each chunk as one `AudioFrame`. Apex showcase
//!     mode — the operator wires `/etc/asound.conf` so the
//!     local producer chain (`pcm.evo`) writes to a
//!     `snd-aloop` loopback playback half; the multiroom
//!     plugin reads the loopback capture half, fans frames
//!     out to receivers, and (when `alsa_pcm` is configured)
//!     renders source-local DAC audio through the same
//!     scheduler path.
//!   - Synthetic mode (`source_pcm = ""` or unset, default):
//!     synthesises a 440 Hz sine-wave test tone at
//!     `pcm_s16_le` / 48000 Hz / stereo. Diagnostic floor —
//!     the substrate is observable without any ALSA config.
//! - `role = "receiver"` — subscribe to incoming audio
//!   frames via [`evo_plugin_sdk::contract::audio_plane::AudioPlaneHandle::subscribe_audio_frames`]
//!   and write the decoded PCM bytes to the local ALSA
//!   playback device named in the config. The receiver
//!   schedules every frame against a presentation-time
//!   anchor (set on the first frame received) plus an
//!   operator-tunable `leader_ms` budget so playback is
//!   bit-perfect (no sample drops, no sample inserts)
//!   regardless of network jitter inside the budget. Late
//!   frames are still rendered (they catch up against the
//!   ALSA hardware buffer); the only "drift defence" the
//!   operator turns is `leader_ms`. Underruns (no frame
//!   due at a render tick) write one period of silence and
//!   bump an operator-visible counter, so playback
//!   continuity holds.
//! - `role = "auto"` (default) — observe-only: subscribe
//!   and count incoming frames but do NOT engage capture or
//!   playback. Useful for substrate diagnostics + the future
//!   election-driven role flipping that will replace the
//!   manual `source`/`receiver` config once the GroupStore
//!   handle on `LoadContext` lands.
//!
//! ## Initial scope
//!
//! - Codec: raw `pcm_s16_le` (no encoder dependency).
//! - Sample rate: 48 kHz stereo (matches the synthetic tone
//!   AND the typical ALSA hardware default).
//! - Source: ALSA capture PCM when `source_pcm` is set;
//!   synthetic 440 Hz sine generator as diagnostic fallback.
//! - Receiver: ALSA writei to the configured playback PCM
//!   when the `alsa-substrate` Cargo feature is enabled; on
//!   builds without the feature the receiver counts frames
//!   without rendering.
//!
//! Operator config (`/etc/evo/plugins.d/multiroom.evo-native.toml`):
//!
//! ```toml
//! role = "source"             # "source" | "receiver" | "auto"
//! group_id = "<uuid>"         # required when role = "source"
//! group_members = [           # required when role = "source"
//!   "<device-id-a>",          # every receiver's device id; the
//!   "<device-id-b>",          # source-host instantiates the group
//! ]                           # locally from this list at load
//! group_member_addresses = [  # required when role = "source"
//!   "<host>:<port>",          # every receiver's audio-plane TCP
//!   "<host>:<port>",          # address; the source-host dials each
//! ]                           # one at load (unidirectional dial)
//! alsa_pcm = "evo"            # ALSA playback device (receiver)
//! source_pcm = "evo_loopback" # ALSA capture device (source);
//!                             # empty/unset => synthetic 440 Hz
//! leader_ms = 200             # presentation-time leader / network
//!                             # latency budget (ms). Tunable live
//!                             # via `multiroom.set_leader_ms`.
//! ```
//!
//! Production-quality additions (FEC / adaptive jitter
//! buffering / predictive buffering / network-class auto-
//! tuning / cooperative peer recovery / source-host election
//! follow / encoded codecs) ride later iterations per the
//! reliability bar in `project-multiroom-position` memory.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![allow(clippy::manual_async_fn)]

use std::future::Future;
use std::sync::Arc;

use evo_plugin_sdk::contract::audio_plane::{AudioFrameSeed, AudioPlaneHandle};
use evo_plugin_sdk::contract::context::SubjectAnnouncer;
use evo_plugin_sdk::contract::subjects::{
    ExternalAddressing, SubjectAnnouncement,
};
use evo_plugin_sdk::contract::{
    BuildInfo, HealthReport, LoadContext, Plugin, PluginDescription,
    PluginError, PluginIdentity, Request, Respondent, Response,
    RuntimeCapabilities,
};
use evo_plugin_sdk::Manifest;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

mod asound_dropin;
mod device_card;

/// Embedded manifest source.
pub const MANIFEST_TOML: &str = include_str!("../manifest.toml");

/// Plugin identity name (must match manifest).
pub const PLUGIN_NAME: &str = "org.evoframework.multiroom.evo-native";

/// Wire-protocol payload version every request / response
/// carries.
const PAYLOAD_VERSION: u32 = 1;

/// Request types this plugin honours. Mirrors
/// `manifest.toml`'s `[capabilities.respondent].request_types`;
/// admission would refuse a mismatch.
const REQUEST_TYPES: &[&str] = &[
    "multiroom.get_status",
    "multiroom.set_leader_ms",
    "audio.multiroom.frame_trace.snapshot",
];

/// Lower bound for operator-set `leader_ms`. Below this the
/// network-jitter budget collapses and the receiver underruns
/// on the first slow packet. 20 ms is one period — the
/// theoretical floor; below it the scheduler cannot run.
const LEADER_MS_MIN: u64 = 20;

/// Upper bound for operator-set `leader_ms`. Above this the
/// end-to-end latency is far enough that source-host control
/// (pause / resume / track-skip) feels laggy. 2000 ms is
/// the practical ceiling for a music-listening UX.
const LEADER_MS_MAX: u64 = 2000;

/// Sample rate the baseline source generator emits at
/// (and the receiver expects). Matches the typical ALSA
/// hardware default; resampling lands as a later improvement.
const BASELINE_SAMPLE_RATE_HZ: u32 = 48_000;

/// Channel count the baseline emits + renders.
const BASELINE_CHANNELS: u16 = 2;

/// Tone frequency the baseline source generator emits. 440 Hz
/// is concert A — universally recognisable when the operator
/// hears it from the receiver.
const BASELINE_TONE_HZ: f32 = 440.0;

/// Frames per audio chunk emitted by the source generator.
/// 960 samples at 48 kHz = 20 ms per chunk — typical real-
/// time audio packet size.
const FRAMES_PER_CHUNK: usize = 960;

/// Periods the receiver's ALSA buffer holds. Four periods @
/// 20 ms per period = ~80 ms hardware-buffer headroom. The
/// presentation-time scheduler decides which frame to feed
/// into the buffer next; this depth is the headroom between
/// writei and audible-at-DAC, not the queueing budget.
#[cfg(feature = "alsa-substrate")]
const RENDER_BUFFER_PERIODS: usize = 4;

/// Default `leader_ms`: how far ahead of presentation time the
/// source emits, and how much network-latency + jitter
/// tolerance the receiver allows before writing each frame to
/// ALSA. 200 ms is the typical baseline for LAN multi-room
/// (Roon RAAT defaults here; AirPlay 2 sits ~150 ms; SRT's
/// recommended `latency` is 4×RTT, typically 80-200 ms).
/// Operators tune via the `leader_ms` plugin config + the
/// `multiroom.set_leader_ms` runtime verb.
const DEFAULT_LEADER_MS: u64 = 200;

/// Scheduler tick period. The receiver wakes every
/// `SCHEDULER_TICK_MS` milliseconds to push any frames whose
/// scheduled render time has arrived into ALSA. Tighter than
/// the 20 ms frame budget so the scheduler can hit
/// sub-period precision.
#[cfg(feature = "alsa-substrate")]
const SCHEDULER_TICK_MS: u64 = 5;

/// Hard cap for receiver queued frames awaiting presentation
/// time. Protects against runaway memory/latency growth under
/// prolonged scheduler starvation.
#[cfg(feature = "alsa-substrate")]
const MAX_RECEIVER_QUEUE_FRAMES: usize = 250;

/// Operator config persisted at
/// `/etc/evo/plugins.d/multiroom.evo-native.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
struct PluginConfig {
    /// Role this node should adopt. See module-level docs.
    #[serde(default = "default_role")]
    role: Role,
    /// Group id frames are fanned out to (required when
    /// `role = "source"`).
    #[serde(default)]
    group_id: Option<String>,
    /// Group member device ids (required when
    /// `role = "source"`; ignored when `role = "receiver"` or
    /// `role = "auto"`). The source-host plugin instantiates
    /// the group locally on load using this list — operator
    /// declares membership in plugin config rather than
    /// having to call the `create_group` wire op separately.
    /// Single source of truth for group membership lives in
    /// the source-host's plugin TOML; receivers do not need
    /// the list because the audio-plane receive path renders
    /// every frame that arrives regardless of group.
    #[serde(default)]
    group_members: Vec<String>,
    /// Reachable address (`host:port`) of every receiver the
    /// source-host should dial on load. Required when
    /// `role = "source"`; ignored when `role = "receiver"` or
    /// `role = "auto"`. Order is irrelevant. The source-host
    /// is the active dialer (receivers stay passive
    /// listeners), so the dial direction is unambiguous and
    /// the audio-plane TCP session is owned by exactly one
    /// peer — eliminates the duplicate-connect race where two
    /// peers race to open the same control channel and one
    /// silently wins. Each address is fed to
    /// `audio_plane.dial_peer()` once per plugin load.
    /// Idempotent: an already-established peer connection is a
    /// successful no-op.
    #[serde(default)]
    group_member_addresses: Vec<String>,
    /// ALSA playback device the receiver writes to. Defaults
    /// to `"evo"` — the modular pipeline pcm name
    /// delivery.alsa stocks. Operators with multiple cards
    /// or non-default routing override here.
    #[serde(default = "default_alsa_pcm")]
    alsa_pcm: String,
    /// ALSA capture device the source reads from in capture
    /// mode. When set (and the `alsa-substrate` Cargo feature
    /// is on), `role = "source"` opens this PCM and reads
    /// `pcm_s16_le` / 48000 Hz / stereo in 20 ms chunks,
    /// fanning each chunk out as one audio frame. Typical
    /// operator-deployed value is `"evo_loopback"`, paired
    /// with an `asound.conf` `pcm.tee` plug that forks
    /// `pcm.evo` between the local DAC and the loopback
    /// playback half (`hw:Loopback,0`); the capture half
    /// (`hw:Loopback,1`) is what this plugin reads. When
    /// empty / unset, source role falls back to the
    /// synthetic 440 Hz tone generator (diagnostic floor).
    #[serde(default)]
    source_pcm: String,
    /// Presentation-time leader in milliseconds: how far
    /// ahead of audible render the source emits each frame,
    /// and the network-latency + jitter budget the receiver
    /// allocates before scheduling each frame's writei into
    /// ALSA. Lower = lower end-to-end latency, less
    /// tolerance for slow networks. Higher = more tolerance
    /// for slow networks, slightly higher latency. The
    /// receiver schedules every frame against its
    /// presentation_time_ms anchor so playback is
    /// bit-perfect (no sample drops, no sample inserts)
    /// regardless of jitter inside the budget. Operators
    /// tune live via `multiroom.set_leader_ms`.
    #[serde(default = "default_leader_ms")]
    leader_ms: u64,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            role: default_role(),
            group_id: None,
            group_members: Vec::new(),
            group_member_addresses: Vec::new(),
            alsa_pcm: default_alsa_pcm(),
            source_pcm: String::new(),
            leader_ms: default_leader_ms(),
        }
    }
}

fn default_role() -> Role {
    Role::Auto
}

fn default_alsa_pcm() -> String {
    "evo".to_string()
}

fn default_leader_ms() -> u64 {
    DEFAULT_LEADER_MS
}

/// Plugin role. Set via operator config.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Role {
    /// Generate audio frames and fan them out to receivers
    /// of `group_id`.
    Source,
    /// Subscribe to incoming audio frames and render to local
    /// ALSA.
    Receiver,
    /// Observe only — count frames, do nothing else.
    Auto,
}

impl Role {
    fn as_wire_str(&self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Receiver => "receiver",
            Self::Auto => "auto",
        }
    }
}

/// Translate the SDK substrate's `Role` into the plugin's
/// internal `Role` enum. The two are wire-string-equivalent;
/// the framework's adapter guarantees the strings match, and
/// the substrate-side `Role` is the same three-variant enum
/// the plugin uses.
fn role_from_substrate(r: evo_plugin_sdk::multiroom_substrate::Role) -> Role {
    match r {
        evo_plugin_sdk::multiroom_substrate::Role::Source => Role::Source,
        evo_plugin_sdk::multiroom_substrate::Role::Receiver => Role::Receiver,
        evo_plugin_sdk::multiroom_substrate::Role::Auto => Role::Auto,
    }
}

/// Role-engaged state — what the plugin tracks while a role
/// is active. Moves out of the plugin struct's `&mut self` so
/// a substrate-subscriber task can lock the Mutex and
/// reconfigure on operator gestures without going through the
/// plugin trait's call surface.
///
/// `shutdown` is replaced on every engagement: notifying the
/// old `Notify` releases the prior role's source/receiver
/// tasks; the new `Notify` is the signal for the new tasks
/// just spawned.
struct RoleEngagement {
    /// Role currently engaged. `Role::Auto` means no DAC /
    /// audio-plane engagement; DAC stays free for local MPD.
    role: Role,
    /// Group id currently engaged (Some only when role is
    /// Source or Receiver and a group exists in substrate).
    group_id: Option<String>,
    /// Source-side task; spawned for Source role only.
    source_task: Option<JoinHandle<()>>,
    /// Receiver-side task; spawned for Receiver role + for
    /// the source-local DAC one-renderer-pipeline.
    receiver_task: Option<JoinHandle<()>>,
    /// Shutdown signal for the currently-engaged tasks. A
    /// `notify_waiters()` releases both source + receiver
    /// task; the engage_role function replaces this with a
    /// fresh `Arc<Notify>` on every engagement so a newly
    /// spawned task sees a clean signal.
    shutdown: Arc<Notify>,
}

impl RoleEngagement {
    fn idle() -> Self {
        Self {
            role: Role::Auto,
            group_id: None,
            source_task: None,
            receiver_task: None,
            shutdown: Arc::new(Notify::new()),
        }
    }
}

/// Bundle of `Arc`-shared handles the role-engagement code
/// needs to spawn source / receiver tasks. Cloned once per
/// engagement (cheap — every field is already an `Arc`).
/// Lets the substrate-subscriber task carry one struct
/// instead of a dozen captured `Arc`s.
struct RoleEngagementContext {
    audio_plane: Arc<dyn AudioPlaneHandle>,
    /// Subject-announcer handle. Used by `engage_role` to
    /// publish the local-role singleton subject
    /// (`audio_multiroom_local_role`) on every engagement
    /// change so on-node consumers (audio.terminus's
    /// leader-of-active-group gate) see the effective role
    /// without needing the local device id.
    subject_announcer: Arc<dyn SubjectAnnouncer>,
    alsa_pcm: String,
    source_pcm: String,
    // Receiver-side counters live in this context so the
    // spawn sites (gated on the alsa-substrate feature) can
    // hand them to `run_receiver_task`. Without that feature
    // there is no receiver task and these fields are unread,
    // but the plugin still constructs and exports the counters
    // via wire-op responses, so the fields must remain.
    #[cfg_attr(not(feature = "alsa-substrate"), allow(dead_code))]
    frames_received: Arc<std::sync::atomic::AtomicU64>,
    frames_sent: Arc<std::sync::atomic::AtomicU64>,
    #[cfg_attr(not(feature = "alsa-substrate"), allow(dead_code))]
    leader_ms: Arc<std::sync::atomic::AtomicU64>,
    /// The stored delay of this device in its group, in ms.
    /// Written whenever the substrate is read for the local
    /// group; the receiver adds it to each frame's render time.
    member_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// The delay a parent group stores for this device's group,
    /// in ms. Written on the same substrate reads; the receiver
    /// adds it to each frame's render time.
    parent_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    #[cfg_attr(not(feature = "alsa-substrate"), allow(dead_code))]
    receiver_underruns: Arc<std::sync::atomic::AtomicU64>,
    #[cfg_attr(not(feature = "alsa-substrate"), allow(dead_code))]
    receiver_queue_depth: Arc<std::sync::atomic::AtomicU64>,
    #[cfg_attr(not(feature = "alsa-substrate"), allow(dead_code))]
    source_capture_drops: Arc<std::sync::atomic::AtomicU64>,
    #[cfg_attr(not(feature = "alsa-substrate"), allow(dead_code))]
    receiver_frame_drops: Arc<std::sync::atomic::AtomicU64>,
    /// Plugin's trace-state slot. Source-role engagement
    /// fills it on capture-mode startup; receiver / auto
    /// engagement clears it. Mutex'd so the substrate
    /// subscriber can swap the slot atomically.
    #[cfg(feature = "alsa-substrate")]
    trace_state_slot: Arc<tokio::sync::Mutex<Option<Arc<TraceState>>>>,
}

/// Engage the plugin in the supplied role, reconfiguring
/// DAC / capture / audio-plane in place. Idempotent on
/// unchanged `(role, group_id)`; tears down current
/// engagement and spawns fresh tasks when either changes.
///
/// This is the function the substrate-subscriber task calls
/// on every `RoleChange` / `GroupChange` affecting the local
/// device. The plugin's `load()` also calls it once with the
/// substrate-derived (or TOML-fallback) initial values, so
/// the engagement path is identical at admit-time and at
/// every subsequent operator gesture.
///
/// `members` and `member_addresses` are used only when the
/// new role is `Source` (the source-host upserts the group +
/// dials each receiver). Receiver / Auto engagement ignores
/// them.
async fn engage_role(
    state: &Arc<tokio::sync::Mutex<RoleEngagement>>,
    ctx: &RoleEngagementContext,
    local_device_id: &str,
    role: Role,
    group_id: Option<String>,
    members: Vec<String>,
    member_addresses: Vec<String>,
) {
    let mut engaged = state.lock().await;

    // Live-group gate. The local-playback floor invariant says
    // configured role alone MUST NOT cause any hardware claim;
    // a group with no other-than-local members is not "live" in
    // the operational sense and must NOT engage source / receiver
    // tasks. The configured role stays in the substrate
    // unchanged — only this engage-cycle is demoted to Auto so
    // pcm.evo reaches the DAC directly. A subsequent
    // GroupChange that adds members re-fires this function with
    // members populated; the engagement promotes naturally to
    // the configured role.
    let group_is_live =
        group_id.is_some() && members.iter().any(|m| m != local_device_id);
    let effective_role = match (role, group_is_live) {
        (Role::Source | Role::Receiver, false) => Role::Auto,
        _ => role,
    };

    // Idempotent no-op on unchanged engagement. Comparing role
    // + group_id captures the substrate's mutation surface
    // (member churn within the same group is handled by the
    // audio-plane fan-out; per-member redial only happens on
    // group change).
    if engaged.role == effective_role && engaged.group_id == group_id {
        return;
    }

    // Tear down prior engagement: notify the prior tasks'
    // shutdown signal, await their exit. The order matters —
    // notifying releases tokio::select! arms inside the tasks
    // so the next .await on the JoinHandle resolves promptly.
    engaged.shutdown.notify_waiters();
    if let Some(t) = engaged.source_task.take() {
        let _ = t.await;
    }
    if let Some(t) = engaged.receiver_task.take() {
        let _ = t.await;
    }
    // When the prior engagement was Source, the audio plane's
    // outbound peer connections were dialed by the source-host
    // task. With the source task gone, those connections are
    // stale: they would otherwise persist as ESTABLISHED TCP
    // with their write tasks alive, holding socket fds for no
    // audible purpose. Close them explicitly. Inbound
    // connections (other peers' source-hosts dialing us) are
    // preserved — those belong to the remote source-hosts and
    // survive local role changes.
    if engaged.role == Role::Source {
        ctx.audio_plane.close_outbound_connections().await.ok();
    }
    // Drop-in lifecycle: remove the source-mode asound drop-in
    // unconditionally on every teardown. The Source arm below
    // re-installs a fresh one when (and only when) the new
    // engagement is Source. Removing a non-existent drop-in is
    // a no-op so this is safe regardless of prior role. The
    // playback.mpd plugin's asound-watcher picks up the change
    // and cycles MPD output so the next PCM-open re-resolves
    // pcm.evo against the post-removal composition.
    if let Err(e) = asound_dropin::remove_source_drop_in() {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "remove_source_drop_in failed during engage teardown; \
             pcm.evo may not collapse back to direct-to-DAC \
             until the file is removed manually"
        );
    }
    // Clear any source-role trace state — the new engagement
    // either replaces it (Source w/ capture) or leaves it
    // cleared (Receiver / Auto).
    #[cfg(feature = "alsa-substrate")]
    {
        *ctx.trace_state_slot.lock().await = None;
    }
    // Fresh shutdown signal for the about-to-be-spawned tasks.
    let shutdown = Arc::new(Notify::new());
    engaged.shutdown = Arc::clone(&shutdown);
    engaged.role = effective_role;
    engaged.group_id = group_id.clone();

    // Publish the local-role singleton subject. Consumers on
    // the same node (audio.terminus's leader-of-active-group
    // gate; future post-mixer plugins) subscribe to the fixed
    // addressing `(LOCAL_ROLE_SCHEME, LOCAL_ROLE_VALUE)` and
    // gate on the effective role. Publish AFTER the engagement
    // state mutation so subscribers' next read of the role
    // matches what the engagement just transitioned to.
    publish_local_role(&ctx.subject_announcer, effective_role).await;

    // Spawn the role-appropriate tasks. The match key is the
    // *effective* role — the live-group gate above may have
    // demoted a configured Source/Receiver to Auto when no
    // non-local member is in the group. Hardware claims happen
    // only in the Source and Receiver arms; Auto is the floor
    // (no DAC open, no loopback, no peer dial).
    match effective_role {
        Role::Source => {
            let Some(gid) = group_id.clone() else {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    "engage_role(Source) called with no group_id; \
                     source-host engagement refused"
                );
                return;
            };
            // Install the source-mode asound drop-in BEFORE
            // dialing peers or spawning the capture task. The
            // drop-in redefines pcm.evo to route through
            // snd-aloop's playback half; the MPD plugin's
            // asound-watcher will cycle MPD output on the
            // filesystem change so MPD's writes start flowing
            // into the loopback by the time the source task is
            // reading the capture half. A drop-in install
            // failure (read-only /etc/asound.d, permission
            // denied, ENOSPC) is logged but does not refuse
            // engagement: the audio-plane fan-out still works
            // against the source task's synthetic-tone path
            // when no PCM is reachable, so the substrate-level
            // engagement state is honest about being in Source
            // even when the local hardware wiring failed.
            if let Err(e) = asound_dropin::install_source_drop_in() {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    group_id = %gid,
                    error = %e,
                    "install_source_drop_in failed; source-mode \
                     loopback bridge unavailable on this device"
                );
            } else {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    group_id = %gid,
                    drop_in = asound_dropin::DROP_IN_PATH,
                    "installed source-mode asound drop-in"
                );
            }
            // Source-host instantiates the group locally,
            // dials each receiver. Idempotent against the
            // framework's group store + audio-plane handle —
            // re-engaging with the same group is a no-op at
            // the framework substrate level.
            if let Err(e) = ctx
                .audio_plane
                .upsert_group(
                    gid.clone(),
                    format!("multiroom:{gid}"),
                    members.clone(),
                )
                .await
            {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    group_id = %gid,
                    error = %e,
                    "source-host upsert_group failed during engagement; \
                     proceeding without group instantiation"
                );
            }
            for addr in &member_addresses {
                if let Err(e) = ctx.audio_plane.dial_peer(addr.clone()).await {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        group_id = %gid,
                        addr = %addr,
                        error = %e,
                        "source-host dial_peer failed during engagement"
                    );
                }
            }
            // Spawn the source task — synthetic tone or ALSA
            // capture per source_pcm config.
            let frames_sent = Arc::clone(&ctx.frames_sent);
            let source_shutdown = Arc::clone(&shutdown);
            let handle = Arc::clone(&ctx.audio_plane);
            let source_pcm = ctx.source_pcm.clone();
            let gid_for_task = gid.clone();
            let source_task = if source_pcm.is_empty() {
                tokio::spawn(async move {
                    run_source_tone_generator(
                        handle,
                        gid_for_task,
                        frames_sent,
                        source_shutdown,
                    )
                    .await;
                })
            } else {
                #[cfg(feature = "alsa-substrate")]
                {
                    let pcm = source_pcm.clone();
                    let local_alsa_pcm = if ctx.alsa_pcm.is_empty() {
                        None
                    } else {
                        Some(ctx.alsa_pcm.clone())
                    };
                    let trace_state = Arc::new(TraceState::new(100));
                    *ctx.trace_state_slot.lock().await =
                        Some(Arc::clone(&trace_state));
                    let task_trace_state = Some(Arc::clone(&trace_state));
                    let capture_drops = Arc::clone(&ctx.source_capture_drops);
                    tokio::spawn(async move {
                        run_source_capture_task(
                            handle,
                            gid_for_task,
                            frames_sent,
                            source_shutdown,
                            pcm,
                            local_alsa_pcm,
                            capture_drops,
                            task_trace_state,
                        )
                        .await;
                    })
                }
                #[cfg(not(feature = "alsa-substrate"))]
                {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        source_pcm = %source_pcm,
                        "source_pcm set but alsa-substrate feature disabled \
                         at build time; falling back to synthetic tone"
                    );
                    tokio::spawn(async move {
                        run_source_tone_generator(
                            handle,
                            gid_for_task,
                            frames_sent,
                            source_shutdown,
                        )
                        .await;
                    })
                }
            };
            engaged.source_task = Some(source_task);
            tracing::info!(
                plugin = PLUGIN_NAME,
                group_id = %gid,
                source_pcm = %ctx.source_pcm,
                "engaged Source role"
            );
        }
        Role::Receiver => {
            // Receiver always opens the DAC (operator intent
            // is unambiguous). Group_id may be None if
            // substrate has not replicated the group to this
            // node yet; the receiver path renders incoming
            // frames regardless of group. Requires the
            // alsa-substrate feature for the rendering path.
            #[cfg(feature = "alsa-substrate")]
            {
                let counter = Arc::clone(&ctx.frames_received);
                let recv_shutdown = Arc::clone(&shutdown);
                let recv_handle = Arc::clone(&ctx.audio_plane);
                let alsa_pcm = ctx.alsa_pcm.clone();
                let leader_ms = Arc::clone(&ctx.leader_ms);
                let member_delay_ms = Arc::clone(&ctx.member_delay_ms);
                let parent_delay_ms = Arc::clone(&ctx.parent_delay_ms);
                let underruns = Arc::clone(&ctx.receiver_underruns);
                let queue_depth = Arc::clone(&ctx.receiver_queue_depth);
                let frame_drops = Arc::clone(&ctx.receiver_frame_drops);
                let recv_task = tokio::spawn(async move {
                    run_receiver_task(
                        recv_handle,
                        counter,
                        recv_shutdown,
                        alsa_pcm,
                        Role::Receiver,
                        group_id.clone(),
                        leader_ms,
                        member_delay_ms,
                        parent_delay_ms,
                        underruns,
                        queue_depth,
                        frame_drops,
                    )
                    .await;
                });
                engaged.receiver_task = Some(recv_task);
            }
            #[cfg(not(feature = "alsa-substrate"))]
            tracing::warn!(
                plugin = PLUGIN_NAME,
                "Receiver role requested but alsa-substrate feature is \
                 not enabled at build time; no rendering task spawned"
            );
            tracing::info!(
                plugin = PLUGIN_NAME,
                alsa_pcm = %ctx.alsa_pcm,
                "engaged Receiver role"
            );
        }
        Role::Auto => {
            // No DAC engagement; DAC stays free for local MPD.
            // The plugin admits cleanly with no audio-plane
            // tasks; substrate gestures may later transition
            // it to Source or Receiver. Two paths reach here:
            // the operator configured Auto explicitly, or the
            // live-group gate demoted a configured
            // Source/Receiver because no other-than-local
            // member is in the group. The latter is the
            // floor-preserving demotion — log the configured
            // role so the operator can correlate substrate
            // role with engagement decision.
            if role == Role::Auto {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    "engaged Auto role (no DAC, no audio-plane tasks)"
                );
            } else {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    configured_role = role.as_wire_str(),
                    group_id = ?group_id,
                    members = ?members,
                    "engaged Auto (configured role {} demoted: no live \
                     group with non-local members; local-playback floor \
                     preserved)",
                    role.as_wire_str()
                );
            }
        }
    }
}

/// Catalogue-declared subject type for the singleton
/// local-role subject. Matches
/// `[[subjects]] name = "audio_multiroom_local_role"` in
/// `dist/catalogue/audio-rack.toml` (schema lives in
/// `evo-catalogue-schemas/schemas/org.evoframework/audio/
/// multiroom.v1.toml`).
const LOCAL_ROLE_SUBJECT_TYPE: &str = "audio_multiroom_local_role";

/// External-addressing scheme for the singleton local-role
/// subject. One instance per node, addressing value is the
/// constant `LOCAL_ROLE_VALUE`.
const LOCAL_ROLE_SCHEME: &str = "evo.audio.multiroom.local_role";

/// Singleton addressing value. Fixed string so consumers
/// can subscribe to the local node's role without needing
/// to learn its device id.
const LOCAL_ROLE_VALUE: &str = "local";

/// Render the local-role subject's payload for the supplied
/// effective role. Single field `role` carrying the wire
/// string ("source" / "receiver" / "auto"). Matches the
/// catalogue schema's `local_role` enum exactly.
fn render_local_role_state(role: Role) -> serde_json::Value {
    serde_json::json!({ "role": role.as_wire_str() })
}

/// Announce the singleton local-role subject at plugin load
/// with the supplied initial effective role seeded into the
/// announcement's `state` field. Subscribers connecting
/// between this announce and the first `engage_role`
/// transition see the effective role immediately — no
/// separate read round-trip required.
///
/// Best-effort: announcer failures log at WARN and do not
/// fail plugin load. The subject surface degrades honestly
/// — consumers (audio.terminus's gate) fall back to their
/// conservative default (NotPlaying / silent emission) when
/// the subject isn't available.
async fn announce_local_role(
    announcer: &Arc<dyn SubjectAnnouncer>,
    initial_role: Role,
) {
    let addressing =
        ExternalAddressing::new(LOCAL_ROLE_SCHEME, LOCAL_ROLE_VALUE);
    let announcement = SubjectAnnouncement {
        subject_type: LOCAL_ROLE_SUBJECT_TYPE.to_string(),
        addressings: vec![addressing],
        claims: Vec::new(),
        state: render_local_role_state(initial_role),
        announced_at: std::time::SystemTime::now(),
    };
    if let Err(e) = announcer.announce(announcement).await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            initial_role = initial_role.as_wire_str(),
            "announce audio_multiroom_local_role subject failed; \
             on-node leader-gate consumers will fall back to silent \
             emission until the next admit"
        );
    }
}

/// Publish a fresh local-role value on the singleton subject.
/// Called from `engage_role` after every effective-role
/// transition so subscribers see the new value within one
/// broadcast round-trip.
///
/// Best-effort: announcer errors log at WARN and do not
/// fail the engagement. The next engage_role transition
/// republishes — if the announce path comes back the next
/// transition publishes the live state.
async fn publish_local_role(announcer: &Arc<dyn SubjectAnnouncer>, role: Role) {
    let addressing =
        ExternalAddressing::new(LOCAL_ROLE_SCHEME, LOCAL_ROLE_VALUE);
    let state = render_local_role_state(role);
    if let Err(e) = announcer.update_state(addressing, state).await {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            role = role.as_wire_str(),
            "update_state audio_multiroom_local_role failed; \
             on-node leader-gate consumers may see a stale role \
             until the next transition republishes"
        );
    }
}

/// Spawn the substrate-subscriber task that drains
/// `RoleChange` + `GroupChange` events from the framework
/// substrate and calls `engage_role` on the role-engagement
/// Mutex for events affecting the local device.
///
/// The task loops until `shutdown` is notified. On lag
/// (subscriber fell behind), the task continues — substrate
/// reads via `get_role` / `list_groups_for_device` recover
/// the current state on the next event.
#[allow(clippy::too_many_arguments)]
fn spawn_substrate_subscriber(
    state: Arc<tokio::sync::Mutex<RoleEngagement>>,
    ctx: Arc<RoleEngagementContext>,
    handle: Arc<
        dyn evo_plugin_sdk::multiroom_substrate::MultiroomSubstrateHandle,
    >,
    local_device_id: String,
    shutdown: Arc<Notify>,
) -> JoinHandle<()> {
    let mut role_rx = handle.subscribe_role_changes();
    let mut group_rx = handle.subscribe_group_changes();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.notified() => {
                    tracing::debug!(
                        plugin = PLUGIN_NAME,
                        "substrate subscriber: shutdown received"
                    );
                    return;
                }
                role_evt = role_rx.recv() => {
                    match role_evt {
                        Ok(evt) => {
                            handle_role_event(
                                &state,
                                &ctx,
                                &handle,
                                &local_device_id,
                                evt,
                            )
                            .await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            // Slow subscriber — read substrate
                            // to recover.
                            recover_from_substrate(
                                &state,
                                &ctx,
                                &handle,
                                &local_device_id,
                            )
                            .await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            tracing::debug!(
                                plugin = PLUGIN_NAME,
                                "substrate subscriber: role channel closed"
                            );
                            return;
                        }
                    }
                }
                group_evt = group_rx.recv() => {
                    match group_evt {
                        Ok(evt) => {
                            handle_group_event(
                                &state,
                                &ctx,
                                &handle,
                                &local_device_id,
                                evt,
                            )
                            .await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            recover_from_substrate(
                                &state,
                                &ctx,
                                &handle,
                                &local_device_id,
                            )
                            .await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            tracing::debug!(
                                plugin = PLUGIN_NAME,
                                "substrate subscriber: group channel closed"
                            );
                            return;
                        }
                    }
                }
            }
        }
    })
}

async fn handle_role_event(
    state: &Arc<tokio::sync::Mutex<RoleEngagement>>,
    ctx: &RoleEngagementContext,
    handle: &Arc<
        dyn evo_plugin_sdk::multiroom_substrate::MultiroomSubstrateHandle,
    >,
    local_device_id: &str,
    evt: evo_plugin_sdk::multiroom_substrate::RoleChange,
) {
    // Filter to events for the local device only.
    let new_role = match &evt {
        evo_plugin_sdk::multiroom_substrate::RoleChange::Set {
            device_id,
            new_role,
            ..
        } if device_id == local_device_id => role_from_substrate(*new_role),
        evo_plugin_sdk::multiroom_substrate::RoleChange::Cleared {
            device_id,
            ..
        } if device_id == local_device_id => Role::Auto,
        _ => return,
    };
    // Look up the local device's current group (if any) +
    // member metadata.
    let (group_id, members, member_addresses) = resolve_local_group_state(
        handle,
        local_device_id,
        &ctx.member_delay_ms,
        &ctx.parent_delay_ms,
    )
    .await;
    engage_role(
        state,
        ctx,
        local_device_id,
        new_role,
        group_id,
        members,
        member_addresses,
    )
    .await;
}

async fn handle_group_event(
    state: &Arc<tokio::sync::Mutex<RoleEngagement>>,
    ctx: &RoleEngagementContext,
    handle: &Arc<
        dyn evo_plugin_sdk::multiroom_substrate::MultiroomSubstrateHandle,
    >,
    local_device_id: &str,
    evt: evo_plugin_sdk::multiroom_substrate::GroupChange,
) {
    use evo_plugin_sdk::multiroom_substrate::GroupChange;
    // Filter: only events for a group containing the local
    // device matter for engagement decisions.
    let affects_local = match &evt {
        GroupChange::Created(g) | GroupChange::Updated(g) => {
            g.members.iter().any(|m| m == local_device_id)
        }
        GroupChange::Deleted(_) => {
            // Deletion of the local device's group: re-read
            // substrate to see if the local is in any other
            // group; engage_role will disengage if not.
            true
        }
    };
    if !affects_local {
        // A group the device is not in can still be the parent
        // that stores a delay for this device's group.
        refresh_parent_delay_for_device(
            handle,
            local_device_id,
            &ctx.parent_delay_ms,
        )
        .await;
        return;
    }
    let current_role = handle
        .get_role(local_device_id)
        .await
        .map(role_from_substrate)
        .unwrap_or(Role::Auto);
    let (group_id, members, member_addresses) = resolve_local_group_state(
        handle,
        local_device_id,
        &ctx.member_delay_ms,
        &ctx.parent_delay_ms,
    )
    .await;
    engage_role(
        state,
        ctx,
        local_device_id,
        current_role,
        group_id,
        members,
        member_addresses,
    )
    .await;
}

/// Recover engagement state by re-reading substrate after a
/// missed-event lag on the subscribe channel.
async fn recover_from_substrate(
    state: &Arc<tokio::sync::Mutex<RoleEngagement>>,
    ctx: &RoleEngagementContext,
    handle: &Arc<
        dyn evo_plugin_sdk::multiroom_substrate::MultiroomSubstrateHandle,
    >,
    local_device_id: &str,
) {
    let role = handle
        .get_role(local_device_id)
        .await
        .map(role_from_substrate)
        .unwrap_or(Role::Auto);
    let (group_id, members, member_addresses) = resolve_local_group_state(
        handle,
        local_device_id,
        &ctx.member_delay_ms,
        &ctx.parent_delay_ms,
    )
    .await;
    engage_role(
        state,
        ctx,
        local_device_id,
        role,
        group_id,
        members,
        member_addresses,
    )
    .await;
}

/// Determine the plugin's initial engagement at load() time.
///
/// Grace-period semantics — TOML serves as the bootstrap
/// source until substrate gestures supersede it:
/// 1. If substrate is wired AND has a role for this device →
///    substrate wins. Group + members come from substrate.
/// 2. If substrate is wired but empty for this device → use
///    TOML role + group_id + group_members; the substrate
///    later gestures supersede.
/// 3. If substrate is not wired (OOP plugin path; no
///    `multiroom_substrate` in LoadContext) → TOML is the
///    only source.
async fn resolve_initial_engagement(
    handle: Option<
        &Arc<dyn evo_plugin_sdk::multiroom_substrate::MultiroomSubstrateHandle>,
    >,
    local_device_id: &str,
    config: &PluginConfig,
    member_delay_ms: &std::sync::atomic::AtomicU64,
    parent_delay_ms: &std::sync::atomic::AtomicU64,
) -> (Role, Option<String>, Vec<String>, Vec<String>) {
    if let Some(handle) = handle {
        // Check substrate first. get_role() returns Auto on
        // substrate-empty, so use list_explicit_roles() to
        // distinguish explicit operator gesture from default.
        let substrate_role = match handle.list_explicit_roles().await {
            Ok(entries) => entries
                .into_iter()
                .find_map(|(id, role)| (id == local_device_id).then_some(role)),
            Err(_) => None,
        };
        let (substrate_group_id, substrate_members) =
            match handle.list_groups_for_device(local_device_id).await {
                Ok(groups) => {
                    publish_local_member_delay(
                        &groups,
                        local_device_id,
                        member_delay_ms,
                    );
                    refresh_parent_delay(
                        handle,
                        groups.first().map(|g| g.group_id.as_str()),
                        parent_delay_ms,
                    )
                    .await;
                    if let Some(g) = groups.into_iter().next() {
                        (Some(g.group_id), g.members)
                    } else {
                        (None, Vec::new())
                    }
                }
                Err(_) => {
                    publish_local_member_delay(
                        &[],
                        local_device_id,
                        member_delay_ms,
                    );
                    refresh_parent_delay(handle, None, parent_delay_ms).await;
                    (None, Vec::new())
                }
            };
        // If substrate has an explicit role for this device,
        // use it. Else fall back to TOML role.
        let role = substrate_role
            .map(role_from_substrate)
            .unwrap_or(config.role);
        // Group precedence: substrate group wins; fall back to
        // TOML group_id + group_members.
        let (group_id, members, member_addresses) = match substrate_group_id {
            Some(gid) => (Some(gid), substrate_members, Vec::new()),
            None => (
                config.group_id.clone(),
                config.group_members.clone(),
                config.group_member_addresses.clone(),
            ),
        };
        (role, group_id, members, member_addresses)
    } else {
        // No substrate handle — TOML-only.
        (
            config.role,
            config.group_id.clone(),
            config.group_members.clone(),
            config.group_member_addresses.clone(),
        )
    }
}

/// Read the local device's current group (if any) from
/// substrate. Returns (group_id, member_device_ids,
/// member_addresses). Member addresses are NOT in substrate
/// today (auto-discovered via heartbeat / sticky cache);
/// returned empty so the source-host's dial path becomes a
/// no-op — the audio-plane reaches receivers via mDNS-SD +
/// heartbeat discovery instead.
async fn resolve_local_group_state(
    handle: &Arc<
        dyn evo_plugin_sdk::multiroom_substrate::MultiroomSubstrateHandle,
    >,
    local_device_id: &str,
    member_delay_ms: &std::sync::atomic::AtomicU64,
    parent_delay_ms: &std::sync::atomic::AtomicU64,
) -> (Option<String>, Vec<String>, Vec<String>) {
    match handle.list_groups_for_device(local_device_id).await {
        Ok(groups) => {
            publish_local_member_delay(
                &groups,
                local_device_id,
                member_delay_ms,
            );
            refresh_parent_delay(
                handle,
                groups.first().map(|g| g.group_id.as_str()),
                parent_delay_ms,
            )
            .await;
            // A device belongs to at most one group
            // operationally (multi-group membership is
            // a substrate-permitted-but-operationally-rare
            // shape). Take the first; expand on findings.
            if let Some(g) = groups.into_iter().next() {
                (Some(g.group_id), g.members, Vec::new())
            } else {
                (None, Vec::new(), Vec::new())
            }
        }
        Err(_) => {
            publish_local_member_delay(&[], local_device_id, member_delay_ms);
            refresh_parent_delay(handle, None, parent_delay_ms).await;
            (None, Vec::new(), Vec::new())
        }
    }
}

/// This device's stored delay in a group record, in ms: the
/// `device` entry whose id is this device. A `group` entry that
/// shares the id adds nothing, and a device with no entry
/// reads 0.
fn local_member_delay_ms(
    record: &evo_plugin_sdk::multiroom_substrate::GroupRecord,
    local_device_id: &str,
) -> u64 {
    use evo_plugin_sdk::multiroom_substrate::MemberKind;
    record
        .member_delays
        .iter()
        .find(|d| {
            d.kind == MemberKind::Device && d.member_id == local_device_id
        })
        .map_or(0, |d| u64::from(d.delay_ms))
}

/// Publish the delay of the group the local device is engaged
/// in, which is the first group the substrate lists for it, or
/// 0 when the list is empty (the group is gone or the read
/// failed). The receiver reads the slot on every scheduler tick.
fn publish_local_member_delay(
    groups: &[evo_plugin_sdk::multiroom_substrate::GroupRecord],
    local_device_id: &str,
    slot: &std::sync::atomic::AtomicU64,
) {
    let delay = groups
        .first()
        .map_or(0, |g| local_member_delay_ms(g, local_device_id));
    slot.store(delay, std::sync::atomic::Ordering::Relaxed);
}

/// The delay a parent group stores for this device's group, in
/// ms: the one `group` entry, held by a group other than this
/// device's own, whose id is this device's group. No such entry
/// reads 0, and so do two or more, since there is then no one
/// parent to take it from.
fn parent_group_delay_ms(
    groups: &[evo_plugin_sdk::multiroom_substrate::GroupRecord],
    own_group_id: &str,
) -> u64 {
    use evo_plugin_sdk::multiroom_substrate::MemberKind;
    let mut entries = groups
        .iter()
        .filter(|g| g.group_id != own_group_id)
        .flat_map(|g| g.member_delays.iter())
        .filter(|d| d.kind == MemberKind::Group && d.member_id == own_group_id);
    match (entries.next(), entries.next()) {
        (Some(d), None) => u64::from(d.delay_ms),
        _ => 0,
    }
}

/// Publish the parent delay for the group the local device is
/// engaged in, read from the groups the substrate lists. 0 when
/// the device has no group or the read fails.
async fn refresh_parent_delay(
    handle: &Arc<
        dyn evo_plugin_sdk::multiroom_substrate::MultiroomSubstrateHandle,
    >,
    own_group_id: Option<&str>,
    slot: &std::sync::atomic::AtomicU64,
) {
    let delay = match own_group_id {
        None => 0,
        Some(own) => match handle.list_groups().await {
            Ok(groups) => parent_group_delay_ms(&groups, own),
            Err(_) => 0,
        },
    };
    slot.store(delay, std::sync::atomic::Ordering::Relaxed);
}

/// Re-read which group the local device is in, then publish the
/// parent delay for it. An event for a group the device is not
/// in can only move this slot, so it takes this path alone.
async fn refresh_parent_delay_for_device(
    handle: &Arc<
        dyn evo_plugin_sdk::multiroom_substrate::MultiroomSubstrateHandle,
    >,
    local_device_id: &str,
    slot: &std::sync::atomic::AtomicU64,
) {
    let own = match handle.list_groups_for_device(local_device_id).await {
        Ok(groups) => groups.first().map(|g| g.group_id.clone()),
        Err(_) => None,
    };
    refresh_parent_delay(handle, own.as_deref(), slot).await;
}

/// Parse the embedded plugin manifest.
pub fn manifest() -> Manifest {
    Manifest::from_toml(MANIFEST_TOML).expect(
        "org-evoframework-multiroom-evo-native: embedded manifest must parse",
    )
}

fn plugin_crate_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .expect("CARGO_PKG_VERSION is valid semver")
}

/// Multi-room audio-frame fan-out plugin.
pub struct MultiroomEvoNativePlugin {
    loaded: bool,
    config: PluginConfig,
    audio_plane: Option<Arc<dyn AudioPlaneHandle>>,
    /// Role-engaged state. Held behind an `Arc<Mutex<>>` so a
    /// substrate-subscriber task can lock + reconfigure on
    /// operator gestures without `&mut self` access through
    /// the Plugin trait surface. `RoleEngagement::idle()` at
    /// construction; populated by `engage_role` calls from
    /// load() + the subscriber loop.
    role_engagement: Arc<tokio::sync::Mutex<RoleEngagement>>,
    /// Substrate-subscriber task — drains `RoleChange` +
    /// `GroupChange` events from the framework and calls
    /// `engage_role` on the role-engagement Mutex for events
    /// affecting the local device. `None` when no
    /// `multiroom_substrate` handle was wired into the
    /// `LoadContext`; the plugin falls back to TOML-only
    /// engagement.
    substrate_subscriber: Option<JoinHandle<()>>,
    /// Shutdown signal for the substrate-subscriber task.
    /// Notifying it terminates the subscriber loop without
    /// affecting the currently-engaged role tasks (those have
    /// their own `shutdown` inside `RoleEngagement`).
    subscriber_shutdown: Arc<Notify>,
    frames_received: Arc<std::sync::atomic::AtomicU64>,
    frames_sent: Arc<std::sync::atomic::AtomicU64>,
    /// Operator-tunable presentation-time leader in ms.
    /// Shared with the source + receiver tasks so live
    /// updates via `multiroom.set_leader_ms` take effect
    /// without a plugin reload.
    leader_ms: Arc<std::sync::atomic::AtomicU64>,
    /// This device's stored delay in its group, in ms. Shared
    /// with the receiver task; the substrate reads set it.
    member_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// The delay a parent group stores for this device's group,
    /// in ms. Shared with the receiver task; the substrate reads
    /// set it.
    parent_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// Receiver-side underrun counter: incremented every
    /// time the scheduler reaches a render tick with no
    /// frame in the queue at or before the due time. Each
    /// underrun is one period of silence written to ALSA
    /// to keep playback continuous.
    receiver_underruns: Arc<std::sync::atomic::AtomicU64>,
    /// Receiver-side queue depth (most recent observed).
    /// Snapshot for `multiroom.get_status`; updated by the
    /// receiver scheduler each tick.
    receiver_queue_depth: Arc<std::sync::atomic::AtomicU64>,
    /// Source-side capture bridge send failures. Non-zero
    /// means the capture thread could not hand a chunk to the
    /// async side (typically channel teardown during shutdown).
    source_capture_drops: Arc<std::sync::atomic::AtomicU64>,
    /// Receiver-side frame drops (invalid format, unrelated
    /// group, or stream lag drop reports).
    receiver_frame_drops: Arc<std::sync::atomic::AtomicU64>,
    /// Source-host audible-time trace aggregator state slot.
    /// Populated when the plugin engages source role with
    /// capture mode; the wire-op
    /// `audio.multiroom.frame_trace.snapshot` reads from here.
    /// Held behind `Arc<Mutex<>>` so the substrate subscriber
    /// can swap the slot atomically when the role transitions
    /// to a non-source state.
    #[cfg(feature = "alsa-substrate")]
    trace_state: Arc<tokio::sync::Mutex<Option<Arc<TraceState>>>>,
    /// Subject announcer handed by the framework at load
    /// time. Used to publish per-device card envelopes on
    /// the `audio.multiroom.device_card` subject, one
    /// instance per entity the plugin cares for. `None`
    /// until plugin load completes; cleared on unload so a
    /// re-admission flow starts clean.
    subject_announcer: Option<Arc<dyn SubjectAnnouncer>>,
    /// Local device id captured at load time from the
    /// load context. Used as the addressing value for the
    /// local device's card envelope and as a comparator in
    /// audio-plane self-loopback paths.
    local_device_id: Option<String>,
}

impl MultiroomEvoNativePlugin {
    /// Construct a fresh plugin instance.
    pub fn new() -> Self {
        Self {
            loaded: false,
            config: PluginConfig::default(),
            audio_plane: None,
            role_engagement: Arc::new(tokio::sync::Mutex::new(
                RoleEngagement::idle(),
            )),
            substrate_subscriber: None,
            subscriber_shutdown: Arc::new(Notify::new()),
            frames_received: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            frames_sent: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            leader_ms: Arc::new(std::sync::atomic::AtomicU64::new(
                DEFAULT_LEADER_MS,
            )),
            member_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            parent_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            receiver_underruns: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            receiver_queue_depth: Arc::new(std::sync::atomic::AtomicU64::new(
                0,
            )),
            source_capture_drops: Arc::new(std::sync::atomic::AtomicU64::new(
                0,
            )),
            receiver_frame_drops: Arc::new(std::sync::atomic::AtomicU64::new(
                0,
            )),
            #[cfg(feature = "alsa-substrate")]
            trace_state: Arc::new(tokio::sync::Mutex::new(None)),
            subject_announcer: None,
            local_device_id: None,
        }
    }

    /// Total audio frames received across every connected
    /// source-host peer since plugin load.
    pub fn frames_received(&self) -> u64 {
        self.frames_received
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Total audio frames sent (source-role only).
    pub fn frames_sent(&self) -> u64 {
        self.frames_sent.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Receiver underrun count: scheduler ticks where no frame
    /// was due to render. Each one is a period of silence.
    pub fn receiver_underruns(&self) -> u64 {
        self.receiver_underruns
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Receiver scheduler queue depth (frames buffered waiting
    /// for their presentation_time_ms to arrive).
    pub fn receiver_queue_depth(&self) -> u64 {
        self.receiver_queue_depth
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Source capture bridge send failures.
    pub fn source_capture_drops(&self) -> u64 {
        self.source_capture_drops
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Receiver-side dropped frames (group/format rejects and
    /// lag-reported drop counts).
    pub fn receiver_frame_drops(&self) -> u64 {
        self.receiver_frame_drops
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Current operator-set presentation-time leader (ms).
    pub fn leader_ms(&self) -> u64 {
        self.leader_ms.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn apply_config(&mut self, table: &toml::Table) -> Result<(), PluginError> {
        // toml::Table -> PluginConfig via serde. Unknown keys
        // are silently dropped (default serde behaviour); the
        // documented keys above are the operator-facing
        // surface.
        //
        // Substrate-canonical operator-mutable fields (role,
        // group_id, group_members, group_member_addresses,
        // leader_ms) are no longer required from TOML — they
        // live in the framework's RoleStore + GroupStore and
        // operator gestures via the wire-op surface mutate
        // them. TOML retains them as a grace-period advisory
        // seed: when substrate is empty for this device at
        // admit time, the plugin uses TOML-derived values to
        // engage; when substrate is non-empty, substrate
        // wins.
        let cfg: PluginConfig =
            toml::Value::Table(table.clone()).try_into().map_err(|e| {
                PluginError::Permanent(format!("invalid plugin config: {e}"))
            })?;
        self.leader_ms
            .store(cfg.leader_ms, std::sync::atomic::Ordering::Relaxed);
        self.config = cfg;
        Ok(())
    }

    /// Publish the initial per-device card envelope for the
    /// local device on the `audio.multiroom.device_card`
    /// subject. Called once at plugin load with the state the
    /// plugin can observe immediately (the role badge derived
    /// from the plugin's configured role, the local device
    /// id from the audio-plane handle, and the Idle transport
    /// state as the publish-on-load floor). Subsequent
    /// publish-on-happening paths fold richer state into the
    /// envelope as audio-plane / source-host / clock-sync /
    /// group-membership transitions fire.
    ///
    /// Best-effort: announce failures are logged at WARN and
    /// do not fail plugin load. The card surface degrades
    /// honestly per the universal honest-degradation contract;
    /// an unannounced subject is a UI degradation symptom an
    /// operator surface can render as such.
    async fn announce_local_device_card(&self) {
        let (Some(announcer), Some(device_id)) = (
            self.subject_announcer.as_ref(),
            self.local_device_id.as_ref(),
        ) else {
            return;
        };
        let role_badge = match self.config.role {
            Role::Source => device_card::StateBadge::LeaderOfGroup,
            Role::Receiver => device_card::StateBadge::MemberOfGroup,
            Role::Auto => device_card::StateBadge::Solo,
        };
        // The display name mirrors the device id prefix at the
        // load-context boundary (the framework's device-identity
        // wire op surfaces the operator-editable display name;
        // threading it onto the plugin's load context is owned by
        // the publish-on-happening surface, not this load-time
        // initialiser). The card envelope's display_name field is
        // operator-visible; rendering surfaces fall back to the
        // device-id prefix when the richer plumbing is unset.
        let display_name = format!(
            "evo-{}",
            device_id.split('-').next().unwrap_or(device_id.as_str())
        );
        let envelope =
            device_card::MultiroomDeviceCardEnvelope::initial_for_local_device(
                device_id.clone(),
                display_name,
                role_badge,
            );
        let state = match serde_json::to_value(&envelope) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "failed to serialise initial device-card envelope"
                );
                return;
            }
        };
        let addressing = ExternalAddressing::new(
            device_card::DEVICE_CARD_SCHEME,
            device_id.clone(),
        );
        let announcement = SubjectAnnouncement {
            subject_type: device_card::DEVICE_CARD_SUBJECT_TYPE.to_string(),
            addressings: vec![addressing],
            claims: Vec::new(),
            state,
            announced_at: std::time::SystemTime::now(),
        };
        if let Err(e) = announcer.announce(announcement).await {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                device_or_group_id = %device_id,
                "announce audio.multiroom.device_card subject failed"
            );
        } else {
            tracing::info!(
                plugin = PLUGIN_NAME,
                device_or_group_id = %device_id,
                "audio.multiroom.device_card subject announced for local device"
            );
        }
    }
}

impl Default for MultiroomEvoNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for MultiroomEvoNativePlugin {
    fn describe(&self) -> impl Future<Output = PluginDescription> + Send + '_ {
        async move {
            PluginDescription {
                identity: PluginIdentity {
                    name: PLUGIN_NAME.to_string(),
                    version: plugin_crate_version(),
                    contract: 1,
                },
                runtime_capabilities: RuntimeCapabilities {
                    request_types: REQUEST_TYPES
                        .iter()
                        .map(|s| (*s).to_string())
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
            tracing::info!(plugin = PLUGIN_NAME, "plugin load beginning");
            self.apply_config(&ctx.config)?;

            self.subject_announcer = Some(Arc::clone(&ctx.subject_announcer));

            let audio_plane = ctx
                .audio_plane
                .as_ref()
                .ok_or_else(|| {
                    PluginError::Permanent(
                        "LoadContext.audio_plane = None; \
                         manifest must declare capabilities.audio_plane = \
                         true AND the steward must be configured with \
                         AdmissionEngine::with_audio_plane(...)"
                            .into(),
                    )
                })?
                .clone();
            self.audio_plane = Some(Arc::clone(&audio_plane));
            let local_device_id = audio_plane.local_device_id();
            self.local_device_id = Some(local_device_id.clone());

            // Bundle the Arc-shared handles + counters into a
            // `RoleEngagementContext` the engage_role function
            // + substrate subscriber both consume.
            #[cfg(feature = "alsa-substrate")]
            let trace_state_slot = Arc::clone(&self.trace_state);
            let role_ctx = Arc::new(RoleEngagementContext {
                audio_plane: Arc::clone(&audio_plane),
                subject_announcer: Arc::clone(
                    self.subject_announcer
                        .as_ref()
                        .expect("subject_announcer set during load"),
                ),
                alsa_pcm: self.config.alsa_pcm.clone(),
                source_pcm: self.config.source_pcm.clone(),
                frames_received: Arc::clone(&self.frames_received),
                frames_sent: Arc::clone(&self.frames_sent),
                leader_ms: Arc::clone(&self.leader_ms),
                member_delay_ms: Arc::clone(&self.member_delay_ms),
                parent_delay_ms: Arc::clone(&self.parent_delay_ms),
                receiver_underruns: Arc::clone(&self.receiver_underruns),
                receiver_queue_depth: Arc::clone(&self.receiver_queue_depth),
                source_capture_drops: Arc::clone(&self.source_capture_drops),
                receiver_frame_drops: Arc::clone(&self.receiver_frame_drops),
                #[cfg(feature = "alsa-substrate")]
                trace_state_slot,
            });

            // Determine initial role + group: substrate wins
            // on conflict; fall back to TOML when substrate is
            // empty for this device (bootstrap grace period
            // until first operator-issued substrate gesture).
            let (initial_role, group_id, members, member_addresses) =
                resolve_initial_engagement(
                    ctx.multiroom_substrate.as_ref(),
                    &local_device_id,
                    &self.config,
                    &self.member_delay_ms,
                    &self.parent_delay_ms,
                )
                .await;

            // Floor-invariant precondition: clear any stale
            // source-mode drop-in left behind by a prior process
            // before the first engage decision. A prior process
            // that crashed mid-engagement or that disengaged
            // without running teardown (segfault, OOM-killed, etc.)
            // leaves the active drop-in body on disk; on the next
            // plugin load engage_role's idempotent-no-op shortcut
            // (engaged.role == effective_role on default-state
            // Role::Auto) would skip the teardown and the stale
            // active body would persist. Forcing a placeholder
            // write here keeps pcm.evo collapsed to the base
            // direct-to-DAC definition until an engage_role on a
            // live group writes the active body again. Failure is
            // best-effort: a write error is logged but does not
            // refuse the load (the next engage_role on a live
            // group rewrites the file anyway).
            if let Err(e) = asound_dropin::remove_source_drop_in() {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "remove_source_drop_in failed at plugin load; stale \
                     source-mode body may persist until next engage"
                );
            }

            // Announce the singleton local-role subject BEFORE
            // the first engage_role call. engage_role's
            // publish_local_role uses update_state, which
            // requires the subject to be in the registry —
            // announce here registers + seeds the initial
            // payload so on-node consumers (audio.terminus's
            // leader-of-active-group gate) can subscribe + read
            // the role from the moment this plugin's load
            // completes, independent of when the first
            // operator-gestured engagement happens.
            announce_local_role(
                self.subject_announcer
                    .as_ref()
                    .expect("subject_announcer set above"),
                initial_role,
            )
            .await;

            // Initial engagement — the engage_role function is
            // the same function the substrate subscriber will
            // call on every operator gesture.
            engage_role(
                &self.role_engagement,
                &role_ctx,
                &local_device_id,
                initial_role,
                group_id,
                members,
                member_addresses,
            )
            .await;

            // Spawn the substrate subscriber when the
            // framework wired a handle (in-process admission
            // path; OOP path leaves it None and the plugin
            // operates in TOML-only mode for now).
            if let Some(handle) = ctx.multiroom_substrate.as_ref() {
                let handle = Arc::clone(handle);
                self.substrate_subscriber = Some(spawn_substrate_subscriber(
                    Arc::clone(&self.role_engagement),
                    Arc::clone(&role_ctx),
                    handle,
                    local_device_id.clone(),
                    Arc::clone(&self.subscriber_shutdown),
                ));
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    "substrate subscriber spawned; reactive-only mode active"
                );
            } else {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    "LoadContext.multiroom_substrate = None; plugin running \
                     in TOML-only engagement mode (no substrate subscriber)"
                );
            }

            self.announce_local_device_card().await;
            self.loaded = true;
            tracing::info!(
                plugin = PLUGIN_NAME,
                role = initial_role.as_wire_str(),
                "plugin loaded; audio-plane handle equipped"
            );
            Ok(())
        }
    }

    fn unload(
        &mut self,
    ) -> impl Future<Output = Result<(), PluginError>> + Send + '_ {
        async move {
            // Stop the substrate subscriber first — it could
            // otherwise race the role-engagement teardown by
            // spawning new role tasks during unload.
            self.subscriber_shutdown.notify_waiters();
            if let Some(task) = self.substrate_subscriber.take() {
                let _ = task.await;
            }
            // Disengage the current role: notify role tasks
            // shutdown, await their exit. The role_engagement
            // Mutex owns source_task + receiver_task + shutdown
            // post-refactor.
            let mut engaged = self.role_engagement.lock().await;
            engaged.shutdown.notify_waiters();
            if let Some(task) = engaged.source_task.take() {
                let _ = task.await;
            }
            if let Some(task) = engaged.receiver_task.take() {
                let _ = task.await;
            }
            engaged.role = Role::Auto;
            engaged.group_id = None;
            drop(engaged);
            self.audio_plane = None;
            self.subject_announcer = None;
            self.local_device_id = None;
            self.loaded = false;
            tracing::info!(
                plugin = PLUGIN_NAME,
                frames_received = self.frames_received(),
                frames_sent = self.frames_sent(),
                "plugin unload"
            );
            Ok(())
        }
    }

    fn health_check(&self) -> impl Future<Output = HealthReport> + Send + '_ {
        async move {
            use evo_plugin_sdk::contract::{HealthCheck, HealthStatus};

            let mut checks: Vec<HealthCheck> = Vec::new();
            let now = std::time::SystemTime::now();

            // Subsystem 1: plugin lifecycle state. Unhealthy if the
            // SDK called health_check on a not-yet-loaded plugin
            // (defensive — should never happen but worth surfacing).
            checks.push(HealthCheck {
                name: "plugin_loaded".to_string(),
                status: if self.loaded {
                    HealthStatus::Healthy
                } else {
                    HealthStatus::Unhealthy
                },
                message: Some(format!("loaded={}", self.loaded)),
                last_success: if self.loaded { Some(now) } else { None },
            });

            // Subsystem 2: audio-plane binding. The plugin cannot
            // participate in multi-room transport without an
            // AudioPlaneRuntime handle; missing binding is a hard
            // configuration error.
            let audio_plane_bound = self.audio_plane.is_some();
            checks.push(HealthCheck {
                name: "audio_plane_binding".to_string(),
                status: if audio_plane_bound {
                    HealthStatus::Healthy
                } else {
                    HealthStatus::Unhealthy
                },
                message: Some(if audio_plane_bound {
                    "audio-plane runtime bound".to_string()
                } else {
                    "audio-plane runtime not bound; plugin cannot \
                     transport audio frames"
                        .to_string()
                }),
                last_success: audio_plane_bound.then_some(now),
            });

            // Subsystem 3: role engagement consistency. The
            // engaged role MUST match the configured role; a
            // mismatch means a role transition is in flight or
            // stuck. Brief mismatch is benign; persistent
            // mismatch surfaces here as Degraded.
            let engagement = self.role_engagement.lock().await;
            let configured = self.config.role;
            let engaged = engagement.role;
            let engagement_matches = engaged == configured;
            checks.push(HealthCheck {
                name: "role_engagement".to_string(),
                status: if engagement_matches {
                    HealthStatus::Healthy
                } else {
                    HealthStatus::Degraded
                },
                message: Some(format!(
                    "configured={} engaged={} group_id={}",
                    configured.as_wire_str(),
                    engaged.as_wire_str(),
                    engagement.group_id.as_deref().unwrap_or("<none>")
                )),
                last_success: engagement_matches.then_some(now),
            });
            drop(engagement);

            // Subsystem 4: role-specific data-plane health.
            // Receiver: report underruns relative to frames
            // received. > 10% silence padding is Degraded.
            // Source: report frame-flow snapshot.
            let frames_received = self.frames_received();
            let frames_sent = self.frames_sent();
            let underruns = self
                .receiver_underruns
                .load(std::sync::atomic::Ordering::Relaxed);
            let source_capture_drops = self.source_capture_drops();
            let receiver_frame_drops = self.receiver_frame_drops();
            match self.config.role {
                Role::Receiver => {
                    let underrun_ratio = if frames_received > 0 {
                        underruns as f64 / frames_received as f64
                    } else {
                        0.0
                    };
                    let frame_drop_ratio = if frames_received > 0 {
                        receiver_frame_drops as f64 / frames_received as f64
                    } else {
                        0.0
                    };
                    let degraded =
                        underrun_ratio > 0.10 || frame_drop_ratio > 0.02;
                    checks.push(HealthCheck {
                        name: "receiver_buffer".to_string(),
                        status: if degraded {
                            HealthStatus::Degraded
                        } else {
                            HealthStatus::Healthy
                        },
                        message: Some(format!(
                            "frames_received={frames_received} \
                             underruns={underruns} underrun_ratio={underrun_ratio:.3} \
                             frame_drops={receiver_frame_drops} frame_drop_ratio={frame_drop_ratio:.3}"
                        )),
                        last_success: (!degraded).then_some(now),
                    });
                }
                Role::Source => {
                    let degraded = source_capture_drops > 0;
                    checks.push(HealthCheck {
                        name: "source_capture".to_string(),
                        status: if degraded {
                            HealthStatus::Degraded
                        } else {
                            HealthStatus::Healthy
                        },
                        message: Some(format!(
                            "frames_sent={frames_sent} capture_bridge_failures={source_capture_drops}"
                        )),
                        last_success: (!degraded).then_some(now),
                    });
                }
                Role::Auto => {
                    // Solo / idle. No data-plane work expected;
                    // omit the role-specific subsystem.
                }
            }

            let status = HealthReport::aggregate(&checks);
            HealthReport {
                status,
                detail: Some(format!(
                    "role={} frames_sent={} frames_received={} \
                     underruns={} source_capture_drops={} receiver_frame_drops={}",
                    self.config.role.as_wire_str(),
                    frames_sent,
                    frames_received,
                    underruns, source_capture_drops, receiver_frame_drops,
                )),
                checks,
                reported_at: now,
            }
        }
    }
}

impl Respondent for MultiroomEvoNativePlugin {
    fn handle_request<'a>(
        &'a self,
        req: &'a Request,
    ) -> impl Future<Output = Result<Response, PluginError>> + Send + 'a {
        async move {
            if !self.loaded {
                return Err(PluginError::Permanent(
                    "plugin not loaded".to_string(),
                ));
            }
            match req.request_type.as_str() {
                "multiroom.get_status" => {
                    let payload = serde_json::json!({
                        "v": PAYLOAD_VERSION,
                        "role": self.config.role.as_wire_str(),
                        "group_id": self.config.group_id,
                        "alsa_pcm": self.config.alsa_pcm,
                        "source_pcm": self.config.source_pcm,
                        "leader_ms": self.leader_ms(),
                        "leader_ms_min": LEADER_MS_MIN,
                        "leader_ms_max": LEADER_MS_MAX,
                        "frames_sent": self.frames_sent(),
                        "frames_received": self.frames_received(),
                        "receiver_queue_depth": self.receiver_queue_depth(),
                        "receiver_underruns": self.receiver_underruns(),
                        "source_capture_drops": self.source_capture_drops(),
                        "receiver_frame_drops": self.receiver_frame_drops(),
                    });
                    let body = serde_json::to_vec(&payload).map_err(|e| {
                        PluginError::Permanent(format!(
                            "encode multiroom.get_status response: {e}"
                        ))
                    })?;
                    Ok(Response::for_request(req, body))
                }
                "multiroom.set_leader_ms" => {
                    let body_json: serde_json::Value =
                        serde_json::from_slice(&req.payload).map_err(|e| {
                            PluginError::Permanent(format!(
                                "multiroom.set_leader_ms: payload not JSON: {e}"
                            ))
                        })?;
                    let value = body_json
                        .get("value")
                        .and_then(|v| v.as_u64())
                        .ok_or_else(|| {
                            PluginError::Permanent(
                                    "multiroom.set_leader_ms: \
                                     payload must contain integer 'value' field"
                                        .to_string(),
                                )
                        })?;
                    if !(LEADER_MS_MIN..=LEADER_MS_MAX).contains(&value) {
                        return Err(PluginError::Permanent(format!(
                            "multiroom.set_leader_ms: value {value} out of range \
                             [{LEADER_MS_MIN}, {LEADER_MS_MAX}]"
                        )));
                    }
                    self.leader_ms
                        .store(value, std::sync::atomic::Ordering::Relaxed);
                    tracing::info!(
                        plugin = PLUGIN_NAME,
                        leader_ms = value,
                        "leader_ms updated by operator"
                    );
                    let payload = serde_json::json!({
                        "v": PAYLOAD_VERSION,
                        "leader_ms": value,
                    });
                    let body = serde_json::to_vec(&payload).map_err(|e| {
                        PluginError::Permanent(format!(
                            "encode multiroom.set_leader_ms response: {e}"
                        ))
                    })?;
                    Ok(Response::for_request(req, body))
                }
                "audio.multiroom.frame_trace.snapshot" => {
                    #[cfg(feature = "alsa-substrate")]
                    let (records, window_size) = {
                        let guard = self.trace_state.lock().await;
                        match guard.as_ref() {
                            Some(state) => {
                                (state.snapshot(), state.window_size)
                            }
                            None => (Vec::new(), 0),
                        }
                    };
                    #[cfg(not(feature = "alsa-substrate"))]
                    let (records, window_size): (
                        Vec<serde_json::Value>,
                        usize,
                    ) = (Vec::new(), 0);
                    let payload = serde_json::json!({
                        "v": PAYLOAD_VERSION,
                        "group_id": self.config.group_id,
                        "window_size": window_size,
                        "records": records,
                        "last_update_at_ms": std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0),
                    });
                    let body = serde_json::to_vec(&payload).map_err(|e| {
                        PluginError::Permanent(format!(
                            "encode frame_trace.snapshot response: {e}"
                        ))
                    })?;
                    Ok(Response::for_request(req, body))
                }
                other => Err(PluginError::Permanent(format!(
                    "request type {other:?} declared but no handler wired"
                ))),
            }
        }
    }
}

/// Source-side synthetic-tone generator. Emits PCM frames at
/// the baseline format, 20 ms chunks, monotonic sequence,
/// `presentation_time_ms` set to local-monotonic-now + 100 ms
/// (a small fixed leader for the receiver's jitter buffer to
/// absorb network latency without underrun).
async fn run_source_tone_generator(
    audio_plane: Arc<dyn AudioPlaneHandle>,
    group_id: String,
    sent: Arc<std::sync::atomic::AtomicU64>,
    shutdown: Arc<Notify>,
) {
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;

    let chunk_period = std::time::Duration::from_micros(
        1_000_000 * FRAMES_PER_CHUNK as u64 / BASELINE_SAMPLE_RATE_HZ as u64,
    );
    let mut sequence: u64 = 0;
    let mut phase: f32 = 0.0;
    let phase_step = 2.0 * std::f32::consts::PI * BASELINE_TONE_HZ
        / BASELINE_SAMPLE_RATE_HZ as f32;
    // Amplitude at ~−12 dBFS so the tone is comfortable but
    // clearly audible.
    let amplitude: f32 = 0.25 * i16::MAX as f32;

    let start_monotonic = std::time::Instant::now();
    let mut next_tick = start_monotonic;

    loop {
        tokio::select! {
            _ = shutdown.notified() => {
                tracing::debug!(
                    plugin = PLUGIN_NAME,
                    "source tone generator: shutdown received"
                );
                return;
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                next_tick,
            )) => {}
        }

        // Build one PCM chunk: FRAMES_PER_CHUNK frames * 2
        // channels * 2 bytes-per-sample. Interleaved stereo:
        // L0, R0, L1, R1, ... (mono tone duplicated on both
        // channels).
        let mut pcm = Vec::with_capacity(
            FRAMES_PER_CHUNK * BASELINE_CHANNELS as usize * 2,
        );
        for _ in 0..FRAMES_PER_CHUNK {
            let sample = (phase.sin() * amplitude) as i16;
            phase += phase_step;
            if phase > 2.0 * std::f32::consts::PI {
                phase -= 2.0 * std::f32::consts::PI;
            }
            pcm.extend_from_slice(&sample.to_le_bytes());
            pcm.extend_from_slice(&sample.to_le_bytes());
        }

        // PTS = source-local monotonic time at this frame's
        // emission. `elapsed` already advances at the emit
        // cadence (one tick = chunk_period); adding
        // `sequence * 20` on top double-counts and stretches
        // the receiver's timeline (one wall-clock second of
        // audio becomes two seconds of scheduled render → 2×
        // slow-mo at the receiver).
        let presentation_time_ms = start_monotonic.elapsed().as_millis() as u64;

        let seed = AudioFrameSeed {
            sequence,
            presentation_time_ms,
            codec: "pcm_s16_le".to_string(),
            rate_hz: BASELINE_SAMPLE_RATE_HZ,
            channels: BASELINE_CHANNELS,
            payload_b64: B64.encode(&pcm),
        };

        if let Err(e) = audio_plane
            .fan_out_audio_frame(group_id.clone(), seed)
            .await
        {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "fan_out_audio_frame failed; continuing"
            );
        } else {
            sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        sequence = sequence.saturating_add(1);
        next_tick += chunk_period;
    }
}

/// Source-side ALSA capture task. Opens the operator-supplied
/// capture PCM (typically `evo_loopback` — the capture half of
/// a `pcm.evo` producer path that writes to a `snd-aloop`
/// loopback playback half), reads
/// `pcm_s16_le` / 48000 Hz / stereo in 20 ms chunks, and
/// fans each chunk out as one `AudioFrame`. The blocking ALSA
/// read runs on a dedicated OS thread to keep the tokio
/// runtime free; chunks are bridged into the async side via
/// a bounded mpsc channel with blocking send semantics
/// (lossless bridge): when the async side lags, the capture
/// thread applies back-pressure instead of dropping chunks.
/// This prioritises sample integrity over low-latency
/// continuity.
#[cfg(feature = "alsa-substrate")]
async fn run_source_capture_task(
    audio_plane: Arc<dyn AudioPlaneHandle>,
    group_id: String,
    sent: Arc<std::sync::atomic::AtomicU64>,
    shutdown: Arc<Notify>,
    source_pcm: String,
    local_alsa_pcm: Option<String>,
    capture_drops: Arc<std::sync::atomic::AtomicU64>,
    trace_state: Option<Arc<TraceState>>,
) {
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;

    // Capacity covers ~5 seconds of 20 ms frames. Large
    // enough to smooth transient scheduling hiccups while
    // still bounded for memory safety.
    // Channel item carries the captured chunk + the source-
    // side audible-time-trace stage timestamps the capture
    // thread observed at its own call sites: stage 3a is
    // the moment `io.readi` returned with this chunk's
    // samples; stage 3b is the moment immediately before
    // `tx.send` queues the chunk onto this channel. Both
    // are computed via `audio_plane.monotonic_ns()` so the
    // capture-thread's timestamps reference the same epoch
    // every other audible-time-trace observation on this
    // node uses (the framework runtime's epoch).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<CaptureChunk>(256);

    // Deterministic-exit signal for the OS-level capture
    // thread. The thread polls this atomic in its tight loop
    // (cheap, lock-free) and exits IMMEDIATELY on observe.
    // The async wrapper sets it during shutdown teardown then
    // joins the OS thread (via spawn_blocking) before
    // returning — this guarantees the ALSA capture handle is
    // released before engage_role moves on to the next
    // engagement, eliminating the 100 ms wait-cycle race
    // window where the next engagement's `AlsaRender::open`
    // (or the next source-engagement's capture open) could
    // collide with the prior thread's still-held handle.
    let capture_should_exit =
        Arc::new(std::sync::atomic::AtomicBool::new(false));

    let capture_shutdown = Arc::clone(&shutdown);
    let capture_pcm = source_pcm.clone();
    let capture_audio_plane = Arc::clone(&audio_plane);
    let capture_exit_flag = Arc::clone(&capture_should_exit);
    let capture_thread = std::thread::Builder::new()
        .name("multiroom-capture".into())
        .spawn(move || {
            run_capture_thread(
                capture_pcm,
                tx,
                capture_shutdown,
                capture_audio_plane,
                capture_exit_flag,
                capture_drops,
            );
        });
    let capture_thread = match capture_thread {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "spawn ALSA capture thread failed; source task exiting"
            );
            return;
        }
    };

    let mut sequence: u64 = 0;
    let start_monotonic = std::time::Instant::now();
    let mut local_render = match local_alsa_pcm {
        Some(ref pcm) if !pcm.is_empty() => match AlsaRender::open(pcm) {
            Ok(render) => Some(render),
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    alsa_pcm = %pcm,
                    "source local-render open failed; continuing fan-out without local DAC render"
                );
                None
            }
        },
        _ => None,
    };

    // Audible-time trace state. The source task captures
    // stages 3a / 3b (via the CaptureChunk it receives), 4a /
    // 4b / 5a (locally), then subscribes to the framework's
    // FrameSendEvent broadcast to refine stage 5a per
    // recipient + the FrameTraceReport broadcast to complete
    // each (sequence, receiver) record with stages 5b / 6 /
    // 7. Completed records land in the shared TraceState's
    // rolling window — the wire-op `audio.multiroom.frame_
    // trace.snapshot` reads from there. The state Arc is
    // injected via `trace_state`; when `None` (e.g. unit
    // tests bypassing the aggregator wire-up) the per-frame
    // accounting is skipped without affecting fan-out.
    use std::collections::HashMap;

    let mut source_pending: HashMap<u64, SourceTracePartial> = HashMap::new();
    let mut recipient_pending: HashMap<(u64, String), RecipientTracePartial> =
        HashMap::new();

    let mut frame_send_rx = if trace_state.is_some() {
        match audio_plane.subscribe_frame_send_events().await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "subscribe_frame_send_events failed; trace records \
                     will omit stage 5a (wire_send_ns)"
                );
                None
            }
        }
    } else {
        None
    };
    let mut frame_trace_rx = if trace_state.is_some() {
        match audio_plane.subscribe_frame_trace_reports().await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "subscribe_frame_trace_reports failed; trace records \
                     will be source-only"
                );
                None
            }
        }
    } else {
        None
    };

    // Bounded eviction: at most TRACE_PENDING_MAX entries in
    // each pending map; oldest sequence drops first when an
    // entry is inserted past the bound. Keeps memory + Map
    // ops constant-time regardless of how long the source
    // role runs.
    const TRACE_PENDING_MAX: usize = 256;

    loop {
        tokio::select! {
            _ = shutdown.notified() => {
                tracing::debug!(
                    plugin = PLUGIN_NAME,
                    "source capture task: shutdown received"
                );
                break;
            }
            chunk = rx.recv() => {
                let CaptureChunk {
                    capture_readi_return_ns,
                    mpsc_send_ns,
                    pcm,
                } = match chunk {
                    Some(c) => c,
                    None => {
                        tracing::debug!(
                            plugin = PLUGIN_NAME,
                            "capture channel closed; source task exiting"
                        );
                        break;
                    }
                };
                // Audible-time trace stage 4a: `rx.recv`
                // returned with the chunk.
                let mpsc_recv_ns = audio_plane.monotonic_ns();
                // PTS = source-local monotonic time at this
                // frame's emission. See run_source_tone_generator
                // for the bit-perfect contract — `elapsed`
                // already advances at the emit cadence.
                let presentation_time_ms =
                    start_monotonic.elapsed().as_millis() as u64;
                let seed = AudioFrameSeed {
                    sequence,
                    presentation_time_ms,
                    codec: "pcm_s16_le".to_string(),
                    rate_hz: BASELINE_SAMPLE_RATE_HZ,
                    channels: BASELINE_CHANNELS,
                    payload_b64: B64.encode(&pcm),
                };
                // Audible-time trace stage 4b: immediately
                // before invoking `fan_out_audio_frame`.
                let fanout_enter_ns = audio_plane.monotonic_ns();
                if let Err(e) = audio_plane
                    .fan_out_audio_frame(group_id.clone(), seed)
                    .await
                {
                    tracing::warn!(
                        plugin = PLUGIN_NAME,
                        error = %e,
                        "fan_out_audio_frame failed; continuing"
                    );
                } else {
                    sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if let Some(render) = local_render.as_mut() {
                    if let Err(e) = render.write(&pcm) {
                        tracing::warn!(
                            plugin = PLUGIN_NAME,
                            error = %e,
                            "source local-render write failed; continuing fan-out"
                        );
                    }
                }
                // Record the source-side partial. The aggregator
                // matches FrameSendEvent + FrameTraceReport
                // entries against this by sequence.
                if trace_state.is_some() {
                    if source_pending.len() >= TRACE_PENDING_MAX {
                        if let Some(&oldest_seq) =
                            source_pending.keys().min()
                        {
                            source_pending.remove(&oldest_seq);
                        }
                    }
                    source_pending.insert(
                        sequence,
                        SourceTracePartial {
                            presentation_time_ms,
                            capture_readi_return_ns,
                            mpsc_send_ns,
                            mpsc_recv_ns,
                            fanout_enter_ns,
                        },
                    );
                }
                sequence = sequence.saturating_add(1);
            }
            // FrameSendEvent — per-recipient stage 5a (wire_send_ns).
            Ok(ev) = async {
                match frame_send_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if frame_send_rx.is_some() => {
                let key = (ev.sequence, ev.receiver_device_id.clone());
                if recipient_pending.len() >= TRACE_PENDING_MAX {
                    if let Some(oldest) =
                        recipient_pending.keys().min_by_key(|k| k.0).cloned()
                    {
                        recipient_pending.remove(&oldest);
                    }
                }
                let entry = recipient_pending
                    .entry(key.clone())
                    .or_insert_with(RecipientTracePartial::default);
                entry.wire_send_ns = Some(ev.wire_send_ns);
                try_complete_record(
                    &key,
                    &source_pending,
                    &mut recipient_pending,
                    trace_state.as_deref(),
                ).await;
            }
            // FrameTraceReport — receiver back-report stages 5b / 6 / 7.
            Ok(rep) = async {
                match frame_trace_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if frame_trace_rx.is_some() => {
                let key = (rep.sequence, rep.from_device_id.clone());
                if recipient_pending.len() >= TRACE_PENDING_MAX {
                    if let Some(oldest) =
                        recipient_pending.keys().min_by_key(|k| k.0).cloned()
                    {
                        recipient_pending.remove(&oldest);
                    }
                }
                let entry = recipient_pending
                    .entry(key.clone())
                    .or_insert_with(RecipientTracePartial::default);
                entry.wire_recv_ns = Some(rep.wire_recv_ns);
                entry.scheduler_dequeue_ns = Some(rep.scheduler_dequeue_ns);
                entry.writei_return_ns = Some(rep.writei_return_ns);
                try_complete_record(
                    &key,
                    &source_pending,
                    &mut recipient_pending,
                    trace_state.as_deref(),
                ).await;
            }
        }
    }

    // Do NOT join the capture thread on the async unload
    // path. Joining would block the async task waiting for
    // the OS thread to exit; the thread polls `tx.is_closed()`
    // between reads to detect that exit signal — but `rx`
    // lives in THIS task's frame, so closing the channel
    // only happens after this function returns. Joining
    // here is a deadlock: thread waits on the channel
    // closing, channel closing waits on the function
    // returning, function returning waits on the join. The
    // framework's 10 s plugin-shutdown deadline expires,
    // SIGKILL fires, systemd's 90 s TimeoutStopSec runs
    // out, the restart takes ~90 s.
    //
    // Deterministic join: set the exit flag, drop the rx
    // (closes the channel as a belt-and-braces secondary
    // signal), then await the OS thread's join on a blocking
    // scheduler task. This guarantees the ALSA capture handle
    // is fully released before this function returns — so
    // engage_role's `source_task.await` has the contract that
    // the next engagement can re-open ALSA capture without
    // racing the prior thread's wait cycle.
    //
    // Why this is no longer a deadlock (cf. the prior
    // detach-and-drop shape's docblock): the OS thread now
    // observes `capture_should_exit` directly, not just
    // `tx.is_closed()`. The flag is set synchronously here
    // before the join, so the thread's next 100 ms wait
    // cycle wakes, sees the flag, exits, releases ALSA.
    // Worst-case join wait is bounded by one `pcm.wait(100)`
    // tick (~100 ms) — well within the framework's plugin-
    // shutdown deadline and orders of magnitude shorter than
    // the SIGKILL window the prior detach shape worried
    // about.
    capture_should_exit.store(true, std::sync::atomic::Ordering::SeqCst);
    drop(rx);
    match tokio::task::spawn_blocking(move || capture_thread.join()).await {
        Ok(Ok(())) => {}
        Ok(Err(panic_payload)) => {
            let msg = panic_message_str(&panic_payload);
            tracing::error!(
                panic = %msg,
                "multiroom source-capture: ALSA capture thread panicked during \
                 teardown; ALSA handle may not be cleanly released"
            );
        }
        Err(join_err) => {
            tracing::error!(
                error = %join_err,
                "multiroom source-capture: spawn_blocking join failed during \
                 capture-thread teardown"
            );
        }
    }
}

/// Best-effort conversion of a thread panic payload into a
/// human-readable string for diagnostics. Panic payloads are
/// `Box<dyn Any + Send + 'static>`; the conventional payload
/// shapes are `&'static str` and `String`. Anything else is
/// rendered as a placeholder so the diagnostic remains
/// non-empty.
#[cfg(feature = "alsa-substrate")]
fn panic_message_str(
    payload: &Box<dyn std::any::Any + Send + 'static>,
) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        return (*s).to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "<non-string panic payload>".to_string()
}

/// One capture-thread chunk plus the source-side stage 3a /
/// 3b audible-time trace timestamps the capture thread
/// observed at its own call sites. The async source-capture
/// task picks up the chunk + the two timestamps from the
/// channel and adds stage 4a / 4b at its own call sites
/// before handing the encoded payload to
/// `fan_out_audio_frame`.
#[cfg(feature = "alsa-substrate")]
#[derive(Debug, Clone)]
struct CaptureChunk {
    /// Framework-monotonic ns at which `io.readi(&buf)`
    /// returned with this chunk's samples. Stage 3a.
    capture_readi_return_ns: u64,
    /// Framework-monotonic ns immediately before
    /// `tx.blocking_send(this_chunk)` queued the chunk onto the
    /// async channel. Stage 3b.
    mpsc_send_ns: u64,
    /// PCM samples (pcm_s16_le, interleaved).
    pcm: Vec<u8>,
}

/// Source-side partial trace record observed at the moment
/// the source-capture async task hands the chunk to
/// `fan_out_audio_frame`. Carries every stage the source
/// node observes for this sequence; the per-recipient
/// `wire_send_ns` + the receiver-back-reported triple
/// (wire_recv_ns / scheduler_dequeue_ns / writei_return_ns)
/// arrive separately via the audio-plane's broadcast streams
/// and are joined in [`TraceState`].
#[cfg(feature = "alsa-substrate")]
#[derive(Debug, Clone)]
struct SourceTracePartial {
    presentation_time_ms: u64,
    capture_readi_return_ns: u64,
    mpsc_send_ns: u64,
    mpsc_recv_ns: u64,
    fanout_enter_ns: u64,
}

/// Per-recipient partial trace record. Built incrementally
/// as the source observes the framework's `FrameSendEvent`
/// for this `(sequence, receiver_device_id)` pair (stage 5a)
/// and then as the receiver back-reports its post-decode +
/// post-dequeue + post-writei timestamps (stages 5b / 6 / 7).
#[cfg(feature = "alsa-substrate")]
#[derive(Debug, Clone, Default)]
struct RecipientTracePartial {
    wire_send_ns: Option<u64>,
    wire_recv_ns: Option<u64>,
    scheduler_dequeue_ns: Option<u64>,
    writei_return_ns: Option<u64>,
}

/// Complete per-frame, per-recipient audible-time trace
/// record. The rolling-window state in [`TraceState`]
/// publishes these via the `audio.multiroom.frame_trace`
/// subject + the `audio.multiroom.frame_trace.snapshot`
/// wire-op.
#[cfg(feature = "alsa-substrate")]
#[derive(Debug, Clone, serde::Serialize)]
struct FrameTraceRecord {
    sequence: u64,
    receiver_device_id: String,
    presentation_time_ms: u64,
    source_capture_readi_return_ns: u64,
    source_mpsc_send_ns: u64,
    source_mpsc_recv_ns: u64,
    source_fanout_enter_ns: u64,
    source_wire_send_ns: u64,
    receiver_wire_recv_ns: u64,
    receiver_scheduler_dequeue_ns: u64,
    receiver_writei_return_ns: u64,
    clock_offset_ns: i64,
}

/// Source-host audible-time trace aggregator state. Holds a
/// bounded rolling window of completed [`FrameTraceRecord`]
/// instances. The source-capture task writes through here;
/// the wire-op handler `audio.multiroom.frame_trace.snapshot`
/// reads from it; a separate publisher task observes its
/// updates and emits the canonical
/// `audio.multiroom.frame_trace` subject value.
#[cfg(feature = "alsa-substrate")]
#[derive(Debug)]
struct TraceState {
    window: std::sync::Mutex<std::collections::VecDeque<FrameTraceRecord>>,
    /// Maximum count of records retained in the rolling
    /// window. Operator-configurable in a future commit;
    /// default 100 today.
    window_size: usize,
}

#[cfg(feature = "alsa-substrate")]
impl TraceState {
    fn new(window_size: usize) -> Self {
        Self {
            window: std::sync::Mutex::new(
                std::collections::VecDeque::with_capacity(window_size),
            ),
            window_size,
        }
    }

    fn push(&self, rec: FrameTraceRecord) {
        if let Ok(mut w) = self.window.lock() {
            if w.len() >= self.window_size {
                w.pop_front();
            }
            w.push_back(rec);
        }
    }

    fn snapshot(&self) -> Vec<FrameTraceRecord> {
        self.window
            .lock()
            .map(|w| w.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Helper used by the source-capture task on every
/// `FrameSendEvent` and every `FrameTraceReport` arrival.
/// Looks at the `(sequence, receiver_device_id)` recipient
/// partial: if every receiver-side field is populated AND the
/// source-side partial for the same sequence still exists,
/// composes a [`FrameTraceRecord`], pushes into the rolling
/// window, and removes the recipient entry. The source-side
/// partial stays in place because multiple recipients may
/// reference the same sequence; the bounded eviction in the
/// caller handles the per-sequence cleanup.
#[cfg(feature = "alsa-substrate")]
async fn try_complete_record(
    key: &(u64, String),
    source_pending: &std::collections::HashMap<u64, SourceTracePartial>,
    recipient_pending: &mut std::collections::HashMap<
        (u64, String),
        RecipientTracePartial,
    >,
    trace_state: Option<&TraceState>,
) {
    let Some(state) = trace_state else { return };
    let Some(rec_partial) = recipient_pending.get(key) else {
        return;
    };
    let (
        Some(wire_send_ns),
        Some(wire_recv_ns),
        Some(scheduler_dequeue_ns),
        Some(writei_return_ns),
    ) = (
        rec_partial.wire_send_ns,
        rec_partial.wire_recv_ns,
        rec_partial.scheduler_dequeue_ns,
        rec_partial.writei_return_ns,
    )
    else {
        return;
    };
    let Some(src_partial) = source_pending.get(&key.0) else {
        return;
    };
    let record = FrameTraceRecord {
        sequence: key.0,
        receiver_device_id: key.1.clone(),
        presentation_time_ms: src_partial.presentation_time_ms,
        source_capture_readi_return_ns: src_partial.capture_readi_return_ns,
        source_mpsc_send_ns: src_partial.mpsc_send_ns,
        source_mpsc_recv_ns: src_partial.mpsc_recv_ns,
        source_fanout_enter_ns: src_partial.fanout_enter_ns,
        source_wire_send_ns: wire_send_ns,
        receiver_wire_recv_ns: wire_recv_ns,
        receiver_scheduler_dequeue_ns: scheduler_dequeue_ns,
        receiver_writei_return_ns: writei_return_ns,
        // TODO: source the sync probe's per-peer offset from
        // the audio-plane's ClockSyncRuntime when the SDK
        // surfaces it for plugins. For now this field reports
        // 0 — the same-node deltas (capture -> fanout, etc.)
        // are useful without it; cross-node analyses subtract
        // it manually from the sync-probe wire-op until then.
        clock_offset_ns: 0,
    };
    // High-frequency per-frame trace surface. Canonical
    // operator path is the `audio.multiroom.frame_trace`
    // published subject + the `audio.multiroom.frame_trace.
    // snapshot` wire-op (operator CLI: `evo-plugin-tool
    // admin group frame-trace`). This `trace!` exists as an
    // opt-in debugging surface only, enabled by
    // `RUST_LOG=org_evoframework_multiroom_evo_native=trace`;
    // it must NOT fire at default log levels because at
    // 50 fps × N receivers it would flood the journal and
    // contend with the realtime audio runtime.
    tracing::trace!(
        plugin = PLUGIN_NAME,
        seq = record.sequence,
        recv = %record.receiver_device_id,
        pts_ms = record.presentation_time_ms,
        s3a_ns = record.source_capture_readi_return_ns,
        s3b_ns = record.source_mpsc_send_ns,
        s4a_ns = record.source_mpsc_recv_ns,
        s4b_ns = record.source_fanout_enter_ns,
        s5a_ns = record.source_wire_send_ns,
        s5b_ns = record.receiver_wire_recv_ns,
        s6_ns = record.receiver_scheduler_dequeue_ns,
        s7_ns = record.receiver_writei_return_ns,
        clk_off_ns = record.clock_offset_ns,
        "frame-trace record completed"
    );
    state.push(record);
    recipient_pending.remove(key);
}

/// Capture-open + hwparams-configure outcome. Captures the
/// stage at which configuration failed so the retry loop can
/// log a precise final-state diagnostic, and so test callers
/// asserting against this helper can distinguish recoverable
/// stages from hard ones.
///
/// Marked `#[cfg(feature = "alsa-substrate")]` because the
/// type's `Ok` arm carries an `alsa::PCM`; without the feature
/// the crate is not linked. The retry helper that consumes
/// this type lives outside the cfg gate so its retry-policy
/// logic is testable without alsa-substrate present.
#[cfg(feature = "alsa-substrate")]
#[derive(Debug)]
enum CaptureConfigureStage {
    PcmOpen,
    HwParamsAny,
    SetChannels,
    SetRate,
    SetFormat,
    SetAccess,
    SetPeriodTime,
    SetBufferTime,
    HwParams,
}

#[cfg(feature = "alsa-substrate")]
impl CaptureConfigureStage {
    fn as_str(&self) -> &'static str {
        match self {
            Self::PcmOpen => "alsa::PCM::new",
            Self::HwParamsAny => "alsa::pcm::HwParams::any",
            Self::SetChannels => "set_channels",
            Self::SetRate => "set_rate",
            Self::SetFormat => "set_format",
            Self::SetAccess => "set_access",
            Self::SetPeriodTime => "set_period_time_near",
            Self::SetBufferTime => "set_buffer_time_near",
            Self::HwParams => "pcm.hw_params",
        }
    }
}

/// One attempt at opening + configuring the capture PCM. On
/// success returns a fully-configured PCM ready for
/// `prepare() + start()`; on failure returns the stage name
/// and the underlying alsa::Error so the retry loop can
/// log + decide whether to retry.
///
/// Re-opens the PCM each call: the snd-aloop race that
/// motivates the retry loop only resolves when the kernel
/// sees a fresh handle, so dropping the PCM between attempts
/// is load-bearing.
#[cfg(feature = "alsa-substrate")]
fn try_configure_capture_pcm(
    source_pcm: &str,
) -> Result<alsa::PCM, (CaptureConfigureStage, alsa::Error)> {
    let pcm = alsa::PCM::new(source_pcm, alsa::Direction::Capture, true)
        .map_err(|e| (CaptureConfigureStage::PcmOpen, e))?;
    // `HwParams::any(&pcm)` returns a struct that borrows `pcm`
    // for the lifetime of the value. NLL releases borrows at
    // the borrower's drop, not at last-use, so scoping `hwp`
    // in its own block forces the borrow to end before the
    // `Ok(pcm)` move. Without this scope the function refuses
    // to compile under modern rustc (cannot move out of pcm
    // because it is borrowed by hwp, dropped at end-of-fn).
    {
        let hwp = alsa::pcm::HwParams::any(&pcm)
            .map_err(|e| (CaptureConfigureStage::HwParamsAny, e))?;
        hwp.set_channels(BASELINE_CHANNELS as u32)
            .map_err(|e| (CaptureConfigureStage::SetChannels, e))?;
        hwp.set_rate(BASELINE_SAMPLE_RATE_HZ, alsa::ValueOr::Nearest)
            .map_err(|e| (CaptureConfigureStage::SetRate, e))?;
        hwp.set_format(alsa::pcm::Format::S16LE)
            .map_err(|e| (CaptureConfigureStage::SetFormat, e))?;
        hwp.set_access(alsa::pcm::Access::RWInterleaved)
            .map_err(|e| (CaptureConfigureStage::SetAccess, e))?;
        // Explicit period + buffer time on capture. Without
        // this snd-aloop's defaults yield a ~10-second capture
        // buffer (524288 frames @ 48 kHz observed empirically)
        // which makes capture-side audible latency dependent on
        // a startup-timing race between MPD's first writei and
        // the capture-thread's first readi.
        hwp.set_period_time_near(20_000, alsa::ValueOr::Nearest)
            .map_err(|e| (CaptureConfigureStage::SetPeriodTime, e))?;
        hwp.set_buffer_time_near(80_000, alsa::ValueOr::Nearest)
            .map_err(|e| (CaptureConfigureStage::SetBufferTime, e))?;
        pcm.hw_params(&hwp)
            .map_err(|e| (CaptureConfigureStage::HwParams, e))?;
    }
    Ok(pcm)
}

/// Retry a fallible operation with bounded exponential
/// backoff. Returns the first `Ok` or the LAST `Err` after the
/// attempt budget is exhausted.
///
/// `initial_delay` doubles on each failed attempt; the closure
/// is invoked up to `max_attempts` times. `on_attempt` fires
/// before each attempt (1-indexed) so callers can log the
/// attempt counter without polluting the retry-result shape.
///
/// Sync-thread oriented: uses `std::thread::sleep` between
/// attempts because the multi-room capture thread is an OS
/// thread, not a tokio task. Reuse for async callers would
/// require a parallel async variant.
///
/// The production caller (`run_capture_thread`) is feature-
/// gated on `alsa-substrate`; this helper compiles on that
/// feature OR in `test` builds so the retry-policy contract is
/// verifiable without alsa-substrate present.
#[cfg(any(feature = "alsa-substrate", test))]
fn retry_with_backoff<T, E, F, A>(
    max_attempts: u32,
    initial_delay: std::time::Duration,
    mut op: F,
    mut on_attempt: A,
) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
    A: FnMut(u32),
{
    let mut delay = initial_delay;
    let mut last_err: Option<E> = None;
    for attempt in 1..=max_attempts {
        on_attempt(attempt);
        match op() {
            Ok(v) => return Ok(v),
            Err(e) => {
                last_err = Some(e);
                if attempt < max_attempts {
                    std::thread::sleep(delay);
                    delay = delay.saturating_mul(2);
                }
            }
        }
    }
    Err(last_err.expect("retry loop ran at least once"))
}

/// OS-thread body that owns the ALSA capture handle. Loops
/// reading `FRAMES_PER_CHUNK` frames at a time, pushing each
/// chunk onto the async-side channel. Drops the oldest chunk
/// on channel pressure rather than blocking the capture loop
/// — see `run_source_capture_task`'s docblock for why.
#[cfg(feature = "alsa-substrate")]
fn run_capture_thread(
    source_pcm: String,
    tx: tokio::sync::mpsc::Sender<CaptureChunk>,
    shutdown: Arc<Notify>,
    audio_plane: Arc<dyn AudioPlaneHandle>,
    should_exit: Arc<std::sync::atomic::AtomicBool>,
    capture_drops: Arc<std::sync::atomic::AtomicU64>,
) {
    // Open + configure the capture PCM NON-BLOCKING. In
    // blocking mode `io.readi()` parks indefinitely waiting
    // for samples (e.g. when MPD stops feeding the loopback
    // playback half); the thread can never reach the
    // `tx.is_closed()` poll between iterations and the
    // async unload path hangs until the framework's 10 s
    // plugin-shutdown deadline fires SIGKILL, then systemd's
    // 90 s TimeoutStopSec runs out. Combined with
    // `pcm.wait` below, this thread polls cooperatively
    // every 100 ms.
    //
    // The open + hwparams chain is wrapped in
    // `retry_with_backoff` to cover the snd-aloop
    // start-of-day race: on a fresh source-role first
    // start, the loopback's capture half can fail
    // `set_rate` (or any other hwparams call) with EBUSY
    // because the playback half (typically MPD's
    // audio_output) has not committed kernel state yet.
    // The previous shape exited the thread on the first
    // failure; operator-visible behaviour was
    // "everything else looks fine, audio just isn't
    // flowing" with a single warn line. Four attempts at
    // 100 / 200 / 400 / 800 ms backoff give ~1.5 s for the
    // kernel-state race to settle before giving up; the
    // PCM is dropped between attempts so each retry sees
    // a fresh open. Subsequent rotations across the BASE
    // tag's three-target rig never reproduced the failure;
    // the retry budget is bounded so a hard fault still
    // surfaces promptly.
    let pcm = match retry_with_backoff(
        4,
        std::time::Duration::from_millis(100),
        || try_configure_capture_pcm(&source_pcm),
        |attempt| {
            if attempt > 1 {
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    attempt,
                    source_pcm = %source_pcm,
                    "ALSA capture configure: retrying after \
                     prior-attempt failure"
                );
            }
        },
    ) {
        Ok(p) => p,
        Err((stage, e)) => {
            // LOGGING.md §2: warn (recoverable at the
            // process level — operator restart heals — but
            // operator-visible at the journal since the
            // source plugin's audio chain will not start
            // until the kernel race resolves).
            tracing::warn!(
                plugin = PLUGIN_NAME,
                stage = stage.as_str(),
                error = %e,
                source_pcm = %source_pcm,
                "ALSA capture configure failed after retries; \
                 source task will starve until next plugin reload"
            );
            return;
        }
    };
    {
        // Read back the actually-negotiated values + log.
        // Operators see capture-side audible latency =
        // buffer_ms here. Combined with leader_ms (200 ms)
        // and the renderer's own buffer_ms, this is the
        // honest end-to-end budget.
        match pcm.hw_params_current() {
            Ok(current) => {
                let pf = current.get_period_size().unwrap_or(0);
                let bf = current.get_buffer_size().unwrap_or(0);
                let pm = (pf as u64 * 1000) / BASELINE_SAMPLE_RATE_HZ as u64;
                let bm = (bf as u64 * 1000) / BASELINE_SAMPLE_RATE_HZ as u64;
                tracing::info!(
                    plugin = PLUGIN_NAME,
                    source_pcm = %source_pcm,
                    period_frames = pf,
                    period_ms = pm,
                    buffer_frames = bf,
                    buffer_ms = bm,
                    "ALSA capture hw_params negotiated"
                );
            }
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "hw_params_current readback (capture) failed"
                );
            }
        }
    }
    if let Err(e) = pcm.prepare() {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "pcm.prepare (capture) failed"
        );
        return;
    }
    // Non-blocking capture requires explicit start() to
    // transition from Prepared to Running. In blocking mode
    // the first `readi()` implicitly starts the stream; in
    // non-blocking mode `readi()` returns EAGAIN immediately
    // without starting, so `wait()` perpetually times out
    // and no audio ever flows.
    if let Err(e) = pcm.start() {
        tracing::warn!(
            plugin = PLUGIN_NAME,
            error = %e,
            "pcm.start (capture) failed"
        );
        return;
    }
    let io = match pcm.io_i16() {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "pcm.io_i16 (capture) failed"
            );
            return;
        }
    };
    tracing::info!(
        plugin = PLUGIN_NAME,
        source_pcm = %source_pcm,
        "ALSA capture opened at 48 kHz / 2 ch / pcm_s16_le"
    );

    // shutdown.notified() is an async Notify — we cannot
    // await it from this sync std::thread. The cooperative
    // shutdown signal is the closed channel (`tx.is_closed()`
    // becomes true when the async receiver_task returns and
    // drops `rx`). `pcm.wait(Some(100))` parks for at most
    // 100 ms before returning, so the closed-channel check
    // runs at least every 100 ms even when the loopback
    // playback half has no producer (MPD stopped).
    let _ = &shutdown;
    let mut buf: Vec<i16> =
        vec![0; FRAMES_PER_CHUNK * BASELINE_CHANNELS as usize];
    loop {
        // Deterministic-exit poll: the async wrapper sets
        // `should_exit` before joining this thread. The flag
        // is checked first so we exit promptly without
        // entering another `pcm.wait` window.
        if should_exit.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        if tx.is_closed() {
            break;
        }
        match pcm.wait(Some(100)) {
            Ok(true) => {
                // Data ready; non-blocking readi returns
                // whatever's available (or EAGAIN if the
                // wait/read raced).
                match io.readi(&mut buf) {
                    Ok(frames_read) if frames_read > 0 => {
                        // Audible-time trace stage 3a:
                        // `io.readi` returned with samples.
                        let capture_readi_return_ns =
                            audio_plane.monotonic_ns();
                        let mut pcm_bytes = Vec::with_capacity(
                            frames_read * BASELINE_CHANNELS as usize * 2,
                        );
                        for s in
                            &buf[..frames_read * BASELINE_CHANNELS as usize]
                        {
                            pcm_bytes.extend_from_slice(&s.to_le_bytes());
                        }
                        // Audible-time trace stage 3b:
                        // immediately before queueing onto
                        // the async channel.
                        let mpsc_send_ns = audio_plane.monotonic_ns();
                        // Lossless bridge: block until the
                        // async side drains one slot. This
                        // preserves frame integrity under load
                        // instead of silently dropping chunks.
                        if tx
                            .blocking_send(CaptureChunk {
                                capture_readi_return_ns,
                                mpsc_send_ns,
                                pcm: pcm_bytes,
                            })
                            .is_err()
                        {
                            capture_drops.fetch_add(
                                1,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            break;
                        }
                    }
                    Ok(_) => {
                        // Zero frames — try again on next
                        // wait cycle.
                    }
                    Err(e) => {
                        // EAGAIN (errno 11) is expected on
                        // non-blocking PCM when no data is
                        // ready — silent skip. Other errors
                        // (EPIPE underrun / ESTRPIPE suspend
                        // / etc.) recover via prepare().
                        if e.errno() != 11 {
                            tracing::warn!(
                                plugin = PLUGIN_NAME,
                                error = %e,
                                "ALSA readi (capture) failed; recovering"
                            );
                            let _ = pcm.prepare();
                            let _ = pcm.start();
                        }
                    }
                }
            }
            Ok(false) => {
                // wait timeout — loop, recheck closed
                // channel, wait again. This is the
                // cooperative-shutdown path when no audio
                // is flowing through the loopback.
            }
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    "ALSA pcm.wait (capture) failed; recovering"
                );
                let _ = pcm.prepare();
                let _ = pcm.start();
            }
        }
    }
    tracing::info!(plugin = PLUGIN_NAME, "ALSA capture thread exiting");
}

/// The local time a frame renders: the anchor, plus the frame's
/// offset from the anchor's presentation time, plus the group's
/// `leader_ms`, plus this device's stored member delay, plus the
/// delay a parent group stores for this device's group.
#[cfg(any(test, feature = "alsa-substrate"))]
fn receiver_render_at(
    anchor_local: std::time::Instant,
    offset_ms: u64,
    leader_ms: u64,
    member_delay_ms: u64,
    parent_delay_ms: u64,
) -> std::time::Instant {
    anchor_local
        + std::time::Duration::from_millis(
            offset_ms + leader_ms + member_delay_ms + parent_delay_ms,
        )
}

/// Pop the head of the queue when its render time has come, and
/// return it untouched: the frame, payload included, leaves as
/// it was queued.
#[cfg(any(test, feature = "alsa-substrate"))]
fn take_due_frame(
    queue: &mut std::collections::VecDeque<
        evo_plugin_sdk::contract::AudioFrameReceived,
    >,
    anchor_local: std::time::Instant,
    anchor_pts_ms: u64,
    leader_ms: u64,
    member_delay_ms: u64,
    parent_delay_ms: u64,
    now: std::time::Instant,
) -> Option<evo_plugin_sdk::contract::AudioFrameReceived> {
    let head = queue.front()?;
    let offset_ms = head.presentation_time_ms.saturating_sub(anchor_pts_ms);
    if receiver_render_at(
        anchor_local,
        offset_ms,
        leader_ms,
        member_delay_ms,
        parent_delay_ms,
    ) > now
    {
        return None;
    }
    queue.pop_front()
}

/// Receiver-side task: presentation-time-scheduled bit-perfect
/// renderer. Subscribes to incoming `AudioFrameReceived` events,
/// anchors a local playback timeline to the first frame's
/// `presentation_time_ms`, and schedules every subsequent frame
/// at `anchor_local + (frame.presentation_time_ms - anchor_pts)`.
/// The operator-tunable `leader_ms` adds a fixed offset to the
/// anchor: more leader = more tolerance for network jitter, at
/// the cost of slightly higher end-to-end latency.
///
/// Each frame renders at the anchor plus its offset, the
/// `leader_ms`, this device's stored member delay (the
/// `device` entry of the group record; 0 when there is none),
/// and the delay a parent group stores for this device's group
/// (the one `group` entry on another group; 0 when there is
/// none or more than one).
///
/// Bit-perfect contract: this scheduler never drops a frame to
/// bound drift, and never inserts samples to compensate. Each
/// frame's PCM bytes are written to ALSA verbatim at its
/// scheduled time. Late frames (presentation past local-clock-
/// now at the moment of dequeue) are still rendered — they
/// catch up against ALSA's hardware buffer headroom. The only
/// "drift defence" is the operator-set `leader_ms`: increase it
/// if late-frame events repeat.
///
/// Underrun handling: when the scheduler ticks and no frame is
/// scheduled to render in the next period, one period of
/// digital silence is written to ALSA so playback continuity
/// holds. Each underrun bumps the operator-visible
/// `receiver_underruns` counter.
#[cfg(feature = "alsa-substrate")]
#[allow(clippy::too_many_arguments)]
async fn run_receiver_task(
    audio_plane: Arc<dyn AudioPlaneHandle>,
    counter: Arc<std::sync::atomic::AtomicU64>,
    shutdown: Arc<Notify>,
    alsa_pcm: String,
    role: Role,
    expected_group_id: Option<String>,
    leader_ms: Arc<std::sync::atomic::AtomicU64>,
    member_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    parent_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    underruns: Arc<std::sync::atomic::AtomicU64>,
    queue_depth: Arc<std::sync::atomic::AtomicU64>,
    frame_drops: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut stream = match audio_plane.subscribe_audio_frames().await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(
                plugin = PLUGIN_NAME,
                error = %e,
                "subscribe_audio_frames failed at receiver task startup"
            );
            return;
        }
    };

    let mut seen_peers: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    // Without a usable local DAC the receiver task has no
    // audible work to do; staying alive would only subscribe
    // to the audio-frame broadcast and emit "audio-frame
    // stream lagged" warnings as the broadcast accumulates
    // faster than the unproductive tick can drain it. Exit
    // early instead.
    let mut alsa_render = if alsa_pcm.is_empty() {
        tracing::info!(
            plugin = PLUGIN_NAME,
            role = ?role,
            "receiver task exits: no alsa_pcm configured"
        );
        return;
    } else {
        match AlsaRender::open(&alsa_pcm) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!(
                    plugin = PLUGIN_NAME,
                    error = %e,
                    alsa_pcm = %alsa_pcm,
                    role = ?role,
                    "ALSA playback open failed; receiver task exits — \
                     without a usable DAC the task has no audible work \
                     to do and would only burn the audio-frame broadcast"
                );
                return;
            }
        }
    };

    // Presentation-time anchor: set on first received frame.
    // Future frames' scheduled local time is computed as
    //   anchor_local + (frame.pts_ms - anchor_pts_ms)
    let mut anchor_local: Option<std::time::Instant> = None;
    let mut anchor_pts_ms: Option<u64> = None;
    let mut queue: std::collections::VecDeque<
        evo_plugin_sdk::contract::AudioFrameReceived,
    > = std::collections::VecDeque::new();

    let tick = std::time::Duration::from_millis(SCHEDULER_TICK_MS);
    let mut next_tick = std::time::Instant::now() + tick;

    loop {
        tokio::select! {
            _ = shutdown.notified() => {
                tracing::debug!(
                    plugin = PLUGIN_NAME,
                    "receiver task shutting down on unload notify"
                );
                return;
            }
            res = stream.recv() => {
                match res {
                    Ok(frame) => {
                        if let Some(expected_group) = expected_group_id.as_deref() {
                            if frame.group_id != expected_group {
                                frame_drops.fetch_add(
                                    1,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                                tracing::debug!(
                                    plugin = PLUGIN_NAME,
                                    expected_group_id = %expected_group,
                                    got_group_id = %frame.group_id,
                                    from_device_id = %frame.from_device_id,
                                    "receiver dropped frame from unrelated group"
                                );
                                continue;
                            }
                        }
                        if frame.codec != "pcm_s16_le"
                            || frame.rate_hz != BASELINE_SAMPLE_RATE_HZ
                            || frame.channels != BASELINE_CHANNELS
                            || frame.payload.len() % 4 != 0
                        {
                            frame_drops.fetch_add(
                                1,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            tracing::warn!(
                                plugin = PLUGIN_NAME,
                                codec = %frame.codec,
                                rate_hz = frame.rate_hz,
                                channels = frame.channels,
                                payload_bytes = frame.payload.len(),
                                from_device_id = %frame.from_device_id,
                                group_id = %frame.group_id,
                                "receiver dropped frame with unsupported format"
                            );
                            continue;
                        }
                        counter.fetch_add(
                            1,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        if seen_peers.insert(frame.from_device_id.clone()) {
                            tracing::info!(
                                plugin = PLUGIN_NAME,
                                from_device_id = %frame.from_device_id,
                                group_id = %frame.group_id,
                                codec = %frame.codec,
                                rate_hz = frame.rate_hz,
                                channels = frame.channels,
                                payload_bytes = frame.payload.len(),
                                "first audio frame received from new source-host peer"
                            );
                        }
                        if anchor_local.is_none() {
                            anchor_local = Some(std::time::Instant::now());
                            anchor_pts_ms = Some(frame.presentation_time_ms);
                            tracing::info!(
                                plugin = PLUGIN_NAME,
                                anchor_pts_ms = frame.presentation_time_ms,
                                leader_ms = leader_ms.load(
                                    std::sync::atomic::Ordering::Relaxed,
                                ),
                                "receiver scheduler: playback anchor established"
                            );
                        }
                        queue.push_back(frame);
                        queue.make_contiguous().sort_by(|a, b| {
                            a.presentation_time_ms
                                .cmp(&b.presentation_time_ms)
                                .then_with(|| a.sequence.cmp(&b.sequence))
                        });
                        if queue.len() > MAX_RECEIVER_QUEUE_FRAMES {
                            let to_drop = queue.len() - MAX_RECEIVER_QUEUE_FRAMES;
                            for _ in 0..to_drop {
                                let _ = queue.pop_front();
                            }
                            frame_drops.fetch_add(
                                to_drop as u64,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            tracing::warn!(
                                plugin = PLUGIN_NAME,
                                dropped = to_drop,
                                queue_len = queue.len(),
                                "receiver queue capped; dropped oldest frames to recover"
                            );
                        }
                        queue_depth.store(
                            queue.len() as u64,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    Err(
                        evo_plugin_sdk::contract::audio_plane::AudioFrameStreamError::Lagged {
                            dropped,
                        },
                    ) => {
                        frame_drops.fetch_add(
                            dropped as u64,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        tracing::warn!(
                            plugin = PLUGIN_NAME,
                            dropped = dropped,
                            "audio-frame stream lagged; receiver resets scheduler state"
                        );
                        queue.clear();
                        queue_depth.store(0, std::sync::atomic::Ordering::Relaxed);
                        anchor_local = None;
                        anchor_pts_ms = None;
                    }
                    Err(
                        evo_plugin_sdk::contract::audio_plane::AudioFrameStreamError::Closed,
                    ) => {
                        tracing::debug!(
                            plugin = PLUGIN_NAME,
                            "audio-frame stream closed; receiver task exiting"
                        );
                        return;
                    }
                }
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                next_tick,
            )) => {
                next_tick += tick;
                let now = std::time::Instant::now();
                let leader = leader_ms.load(
                    std::sync::atomic::Ordering::Relaxed,
                );
                let member_delay = member_delay_ms.load(
                    std::sync::atomic::Ordering::Relaxed,
                );
                let parent_delay = parent_delay_ms.load(
                    std::sync::atomic::Ordering::Relaxed,
                );
                let mut rendered_this_tick = 0usize;
                while let (Some(anchor_l), Some(anchor_p)) =
                    (anchor_local, anchor_pts_ms)
                {
                    let Some(frame) = take_due_frame(
                        &mut queue,
                        anchor_l,
                        anchor_p,
                        leader,
                        member_delay,
                        parent_delay,
                        now,
                    ) else {
                        break;
                    };
                    queue_depth.store(
                        queue.len() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    rendered_this_tick += 1;
                    // Audible-time trace stage 6: scheduler
                    // dequeue moment. Captured before the
                    // writei call so the stage_6 -> stage_7
                    // delta isolates the writei cost from
                    // the scheduler-internal cost.
                    let scheduler_dequeue_ns = audio_plane.monotonic_ns();
                    #[cfg(feature = "alsa-substrate")]
                    if let Some(render) = alsa_render.as_mut() {
                        if let Err(e) = render.write(&frame.payload) {
                            tracing::warn!(
                                plugin = PLUGIN_NAME,
                                error = %e,
                                "ALSA writei failed (scheduled render)"
                            );
                        }
                    }
                    #[cfg(not(feature = "alsa-substrate"))]
                    let _ = &frame;
                    // Audible-time trace stage 7: writei
                    // return. Receiver back-reports the
                    // (wire_recv_ns from the frame envelope,
                    // scheduler_dequeue_ns, writei_return_ns)
                    // triple to the source-host so the
                    // source-host's aggregator can complete
                    // each per-frame record.
                    let writei_return_ns = audio_plane.monotonic_ns();
                    let report = evo_plugin_sdk::contract::audio_plane::ReceiverFrameTraceReport {
                        source_device_id: frame.from_device_id.clone(),
                        group_id: frame.group_id.clone(),
                        sequence: frame.sequence,
                        wire_recv_ns: frame.wire_recv_ns,
                        scheduler_dequeue_ns,
                        writei_return_ns,
                    };
                    if let Err(e) = audio_plane
                        .report_frame_trace(report)
                        .await
                    {
                        tracing::debug!(
                            plugin = PLUGIN_NAME,
                            error = %e,
                            "report_frame_trace failed; continuing"
                        );
                    }
                }
                // Underrun guard: if the anchor is established
                // and we ticked past at least one period budget
                // without rendering anything, write silence so
                // ALSA stays primed.
                #[cfg(feature = "alsa-substrate")]
                if rendered_this_tick == 0
                    && anchor_local.is_some()
                    && alsa_render.is_some()
                {
                    if let Some(render) = alsa_render.as_mut() {
                        if render
                            .queued_frames_below(FRAMES_PER_CHUNK as i64)
                        {
                            let silence =
                                vec![
                                    0u8;
                                    FRAMES_PER_CHUNK
                                        * BASELINE_CHANNELS as usize
                                        * 2
                                ];
                            if let Err(e) = render.write(&silence) {
                                tracing::warn!(
                                    plugin = PLUGIN_NAME,
                                    error = %e,
                                    "ALSA silence write failed (underrun)"
                                );
                            } else {
                                underruns.fetch_add(
                                    1,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                            }
                        }
                    }
                }
                #[cfg(not(feature = "alsa-substrate"))]
                let _ = &underruns;
                let _ = rendered_this_tick;
            }
        }
    }
}

/// ALSA playback handle. Opens the configured PCM at the
/// baseline format and writes interleaved `pcm_s16_le` frames
/// via `snd_pcm_writei`. Underruns prepare + retry once; a
/// second underrun in a row is surfaced to the receiver loop
/// as a write error.
#[cfg(feature = "alsa-substrate")]
struct AlsaRender {
    pcm: alsa::PCM,
}

#[cfg(feature = "alsa-substrate")]
impl AlsaRender {
    fn open(name: &str) -> Result<Self, String> {
        let pcm = alsa::PCM::new(name, alsa::Direction::Playback, false)
            .map_err(|e| format!("alsa::PCM::new({name:?}, Playback): {e}"))?;
        {
            let hwp = alsa::pcm::HwParams::any(&pcm)
                .map_err(|e| format!("alsa::pcm::HwParams::any: {e}"))?;
            hwp.set_channels(BASELINE_CHANNELS as u32).map_err(|e| {
                format!("set_channels({}): {e}", BASELINE_CHANNELS)
            })?;
            hwp.set_rate(BASELINE_SAMPLE_RATE_HZ, alsa::ValueOr::Nearest)
                .map_err(|e| {
                    format!("set_rate({BASELINE_SAMPLE_RATE_HZ}, Nearest): {e}")
                })?;
            hwp.set_format(alsa::pcm::Format::s16())
                .map_err(|e| format!("set_format(S16LE): {e}"))?;
            hwp.set_access(alsa::pcm::Access::RWInterleaved)
                .map_err(|e| format!("set_access(RWInterleaved): {e}"))?;
            // Pin the period to one source-frame's worth of
            // samples (20 ms) and the buffer to four periods.
            // ALSA's default is the hardware's largest buffer
            // (typically ~500 ms on consumer DACs), which
            // creates a half-second accumulation between
            // source playback and receiver render — the
            // "drift" the operator hears. Four periods @ 20 ms
            // gives ~80 ms of tolerance which is enough for
            // typical LAN jitter without audible queue-back
            // accumulation.
            hwp.set_period_size(
                FRAMES_PER_CHUNK as alsa::pcm::Frames,
                alsa::ValueOr::Nearest,
            )
            .map_err(|e| {
                format!("set_period_size({FRAMES_PER_CHUNK}, Nearest): {e}")
            })?;
            hwp.set_buffer_size(
                (FRAMES_PER_CHUNK * RENDER_BUFFER_PERIODS) as alsa::pcm::Frames,
            )
            .map_err(|e| format!("set_buffer_size: {e}"))?;
            pcm.hw_params(&hwp)
                .map_err(|e| format!("hw_params commit: {e}"))?;
        }
        // Software params: start playback as soon as the
        // first period is buffered (don't wait for full
        // buffer fill, which would re-introduce the start-of-
        // playback latency the hardware-params tightening
        // just eliminated).
        {
            let swp = pcm
                .sw_params_current()
                .map_err(|e| format!("sw_params_current: {e}"))?;
            swp.set_start_threshold(FRAMES_PER_CHUNK as alsa::pcm::Frames)
                .map_err(|e| {
                    format!("set_start_threshold({FRAMES_PER_CHUNK}): {e}")
                })?;
            swp.set_avail_min(FRAMES_PER_CHUNK as alsa::pcm::Frames)
                .map_err(|e| {
                    format!("set_avail_min({FRAMES_PER_CHUNK}): {e}")
                })?;
            pcm.sw_params(&swp)
                .map_err(|e| format!("sw_params commit: {e}"))?;
        }
        pcm.prepare().map_err(|e| format!("pcm.prepare(): {e}"))?;
        Ok(Self { pcm })
    }

    /// `snd_pcm_status::get_delay` — frames currently queued
    /// in the ALSA playback buffer that have not yet been
    /// rendered to the DAC. Returns `i64` because ALSA's
    /// delay can be slightly negative during initial-fill /
    /// xrun recovery; the scheduler treats negative as
    /// "needs priming".
    fn queued_frames(&self) -> i64 {
        self.pcm.status().map(|s| s.get_delay() as i64).unwrap_or(0)
    }

    /// Convenience: `true` when the ALSA queue is shallower
    /// than `threshold` frames — the scheduler's signal to
    /// write a silence period to keep playback continuous.
    fn queued_frames_below(&self, threshold: i64) -> bool {
        self.queued_frames() < threshold
    }

    fn write(&mut self, payload: &[u8]) -> Result<(), String> {
        // Interleaved s16le: 4 bytes per stereo frame (2 ch
        // * 2 bytes). Decode in place — alsa::pcm::IO::<i16>
        // takes a &[i16] of length frames * channels.
        if payload.len() % 4 != 0 {
            return Err(format!(
                "payload length {} not aligned to s16le stereo frame (4 bytes)",
                payload.len()
            ));
        }
        let frame_count = payload.len() / 4;
        let mut samples = Vec::with_capacity(payload.len() / 2);
        for chunk in payload.chunks_exact(2) {
            samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        let io = self
            .pcm
            .io_i16()
            .map_err(|e| format!("pcm.io_i16(): {e}"))?;
        match io.writei(&samples) {
            Ok(n) if n == frame_count => Ok(()),
            Ok(short) => Err(format!(
                "short write: requested {} frames, wrote {}",
                frame_count, short
            )),
            Err(_) => {
                // Most write errors are EPIPE (underrun) or
                // ESTRPIPE (suspended). Both recover via
                // pcm.prepare() and a retry. baseline
                // treats every writei error as recoverable-
                // once; production hardening adds explicit
                // discrimination + escalation.
                let _ = self.pcm.prepare();
                match io.writei(&samples) {
                    Ok(n) if n == frame_count => Ok(()),
                    Ok(short) => Err(format!(
                        "post-recover short write: requested {} \
                         frames, wrote {}",
                        frame_count, short
                    )),
                    Err(e2) => Err(format!("post-recover write error: {e2}")),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parses() {
        let m = manifest();
        assert_eq!(m.plugin.name, PLUGIN_NAME);
    }

    #[tokio::test]
    async fn describe_matches_embedded_manifest() {
        let p = MultiroomEvoNativePlugin::new();
        let d = p.describe().await;
        let m = manifest();
        assert_eq!(d.identity.name, m.plugin.name);
        assert_eq!(d.identity.version, m.plugin.version);
        let drift =
            evo_plugin_sdk::drift::detect_drift(&m, &d.runtime_capabilities);
        assert!(
            drift.is_empty(),
            "in-tree manifest.toml drifted from runtime describe(): {:?}",
            drift
        );
    }

    /// Production-shipping manifest variant
    /// (`manifest.oop.toml`) carries the same capability
    /// declarations as `manifest.toml` except for the transport
    /// block. The framework's admission gate refuses any plugin
    /// whose manifest declarations drift from the runtime
    /// `describe()` output; without this test the OOP manifest
    /// can drift silently and admission fails only at deploy
    /// time on a real rig.
    #[tokio::test]
    async fn describe_matches_oop_manifest() {
        const MANIFEST_OOP_TOML: &str = include_str!("../manifest.oop.toml");
        let p = MultiroomEvoNativePlugin::new();
        let d = p.describe().await;
        let m = evo_plugin_sdk::Manifest::from_toml(MANIFEST_OOP_TOML)
            .expect("manifest.oop.toml must parse");
        assert_eq!(d.identity.name, m.plugin.name);
        assert_eq!(d.identity.version, m.plugin.version);
        let drift =
            evo_plugin_sdk::drift::detect_drift(&m, &d.runtime_capabilities);
        assert!(
            drift.is_empty(),
            "manifest.oop.toml drifted from runtime describe(): {:?}",
            drift
        );
    }

    #[test]
    fn manifest_declares_reactive_only_lifecycle_mode() {
        // Multi-room plugin's lifecycle contract is reactive-only:
        // observe substrate (group composition, role, leader_ms,
        // endpoint cache, presence) via subscription, reconfigure
        // in place, never tear down for operator-config gestures.
        let m = manifest();
        let life = m
            .lifecycle
            .as_ref()
            .expect("multi-room manifest declares [lifecycle]");
        assert_eq!(
            life.mode,
            evo_plugin_sdk::manifest::LifecycleMode::ReactiveOnly
        );
    }

    #[test]
    fn manifest_declares_non_disruptive_defaults() {
        // The defaults admit the plugin in `auto` mode (no
        // multi-room engagement; DAC free for local MPD) so a
        // substrate-empty / config-broken fall-back is
        // non-disruptive.
        let m = manifest();
        let life = m
            .lifecycle
            .as_ref()
            .expect("multi-room manifest declares [lifecycle]");
        let defaults = life
            .defaults
            .as_ref()
            .expect("multi-room manifest declares [lifecycle.defaults]");
        assert_eq!(
            defaults.fields.get("alsa_pcm"),
            Some(&toml::Value::String("evo".to_string()))
        );
        // source_pcm is "" — operator must install a loopback
        // PCM + gesture into source role to enable capture.
        assert_eq!(
            defaults.fields.get("source_pcm"),
            Some(&toml::Value::String(String::new()))
        );
    }

    #[test]
    fn manifest_bounds_lifecycle_deadlines() {
        // Per-plugin teardown + admit deadlines are bounded;
        // 5000ms each covers the plugin's substrate-read +
        // subscription-registration work on every supported
        // tier.
        let m = manifest();
        let life = m
            .lifecycle
            .as_ref()
            .expect("multi-room manifest declares [lifecycle]");
        assert_eq!(life.teardown_deadline_ms, 5000);
        assert_eq!(life.admit_deadline_ms, 5000);
    }

    #[test]
    fn plugin_construction_is_unloaded() {
        let p = MultiroomEvoNativePlugin::new();
        assert!(!p.loaded);
        assert_eq!(p.frames_received(), 0);
        assert_eq!(p.frames_sent(), 0);
    }

    #[test]
    fn default_role_is_auto() {
        let cfg = PluginConfig::default();
        assert_eq!(cfg.role, Role::Auto);
    }

    #[test]
    fn parse_source_config() {
        let toml_str = r#"
role = "source"
group_id = "abc-123"
group_members = ["device-a", "device-b"]
group_member_addresses = ["10.0.0.2:7331", "10.0.0.3:7331"]
"#;
        let table: toml::Table = toml::from_str(toml_str).unwrap();
        let mut p = MultiroomEvoNativePlugin::new();
        p.apply_config(&table).unwrap();
        assert_eq!(p.config.role, Role::Source);
        assert_eq!(p.config.group_id.as_deref(), Some("abc-123"));
        assert_eq!(
            p.config.group_members,
            vec!["device-a".to_string(), "device-b".to_string()],
        );
        assert_eq!(
            p.config.group_member_addresses,
            vec!["10.0.0.2:7331".to_string(), "10.0.0.3:7331".to_string()],
        );
    }

    #[test]
    fn parse_source_without_group_fields_accepts() {
        // Post-substrate-migration: TOML `role = "source"`
        // without group_id / group_members / group_member_addresses
        // is no longer refused. The substrate (RoleStore +
        // GroupStore) is the canonical source of truth; TOML is
        // an advisory grace-period seed. A source-role TOML
        // without group fields admits cleanly; the plugin
        // engages Auto mode at load (substrate-empty default)
        // and waits for operator gestures via the wire-op
        // surface to populate substrate.
        let toml_str = r#"role = "source""#;
        let table: toml::Table = toml::from_str(toml_str).unwrap();
        let mut p = MultiroomEvoNativePlugin::new();
        p.apply_config(&table)
            .expect("source-role TOML without group fields admits");
        assert_eq!(p.config.role, Role::Source);
        assert!(p.config.group_id.is_none());
        assert!(p.config.group_members.is_empty());
        assert!(p.config.group_member_addresses.is_empty());
    }

    #[test]
    fn parse_source_with_partial_group_fields_accepts() {
        // Partial TOML configuration (group_id without members
        // or addresses) admits — the plugin will fall back to
        // substrate or to Auto mode if substrate is empty.
        let toml_str = r#"
role = "source"
group_id = "abc-123"
"#;
        let table: toml::Table = toml::from_str(toml_str).unwrap();
        let mut p = MultiroomEvoNativePlugin::new();
        p.apply_config(&table)
            .expect("partial source TOML admits under substrate-canonical");
        assert_eq!(p.config.role, Role::Source);
        assert_eq!(p.config.group_id.as_deref(), Some("abc-123"));
        assert!(p.config.group_members.is_empty());
    }

    #[test]
    fn parse_receiver_config() {
        let toml_str = r#"
role = "receiver"
alsa_pcm = "evo"
"#;
        let table: toml::Table = toml::from_str(toml_str).unwrap();
        let mut p = MultiroomEvoNativePlugin::new();
        p.apply_config(&table).unwrap();
        assert_eq!(p.config.role, Role::Receiver);
        assert_eq!(p.config.alsa_pcm, "evo");
    }

    // ---- retry_with_backoff coverage ----
    //
    // The retry helper closes the snd-aloop start-of-day race
    // identified in the risk register: source-role first start
    // can fail `hwparams.set_rate` with EBUSY because the
    // loopback's playback half has not committed kernel state
    // yet. The helper is generic + sync-thread oriented; these
    // tests pin the four behaviours that matter at the retry-
    // policy layer (success on first try, recover-then-succeed,
    // exhaust-and-fail, on_attempt cadence).

    #[test]
    fn retry_returns_ok_on_first_attempt_without_sleeping() {
        let mut attempts = 0u32;
        let started = std::time::Instant::now();
        let result: Result<u32, ()> = super::retry_with_backoff(
            5,
            std::time::Duration::from_millis(50),
            || {
                attempts += 1;
                Ok(attempts)
            },
            |_| {},
        );
        assert_eq!(result, Ok(1));
        assert_eq!(attempts, 1);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(40),
            "first-attempt success must not sleep"
        );
    }

    #[test]
    fn retry_returns_ok_after_recovery() {
        let mut attempts = 0u32;
        let result: Result<u32, &'static str> = super::retry_with_backoff(
            5,
            std::time::Duration::from_millis(10),
            || {
                attempts += 1;
                if attempts < 3 {
                    Err("not yet")
                } else {
                    Ok(attempts)
                }
            },
            |_| {},
        );
        assert_eq!(result, Ok(3));
        assert_eq!(attempts, 3);
    }

    #[test]
    fn retry_returns_last_err_after_exhaustion() {
        let mut attempts = 0u32;
        let result: Result<u32, String> = super::retry_with_backoff(
            3,
            std::time::Duration::from_millis(5),
            || {
                attempts += 1;
                Err(format!("attempt {attempts}"))
            },
            |_| {},
        );
        assert_eq!(result, Err("attempt 3".to_string()));
        assert_eq!(attempts, 3);
    }

    #[test]
    fn retry_fires_on_attempt_callback_for_every_attempt() {
        let mut on_attempt_calls = Vec::new();
        let mut op_calls = 0u32;
        let _result: Result<(), ()> = super::retry_with_backoff(
            4,
            std::time::Duration::from_millis(1),
            || {
                op_calls += 1;
                Err(())
            },
            |attempt| on_attempt_calls.push(attempt),
        );
        assert_eq!(on_attempt_calls, vec![1, 2, 3, 4]);
        assert_eq!(op_calls, 4);
    }

    // ---- member delay in the render time ----

    use evo_plugin_sdk::multiroom_substrate::{
        GroupChangeReceiver, GroupRecord, MemberDelayRecord, MemberKind,
        MultiroomSubstrateError, MultiroomSubstrateHandle,
        Role as SubstrateRole, RoleChangeReceiver,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    fn delay(kind: MemberKind, id: &str, ms: u32) -> MemberDelayRecord {
        MemberDelayRecord {
            kind,
            member_id: id.to_string(),
            delay_ms: ms,
        }
    }

    fn record(group_id: &str, delays: Vec<MemberDelayRecord>) -> GroupRecord {
        GroupRecord {
            group_id: group_id.to_string(),
            display_name: "Den".to_string(),
            members: vec!["me".to_string(), "other".to_string()],
            pinned_source_host: None,
            leader_ms: 200,
            modified_at_ms: 0,
            member_delays: delays,
        }
    }

    #[test]
    fn local_delay_is_the_device_entry_for_this_device() {
        let r = record(
            "g",
            vec![
                delay(MemberKind::Device, "other", 70),
                delay(MemberKind::Device, "me", 40),
            ],
        );
        assert_eq!(local_member_delay_ms(&r, "me"), 40);
        assert_eq!(local_member_delay_ms(&r, "other"), 70);
    }

    #[test]
    fn local_delay_ignores_a_group_entry_with_the_same_id() {
        let r = record(
            "g",
            vec![
                delay(MemberKind::Group, "me", 90),
                delay(MemberKind::Device, "me", 0),
            ],
        );
        assert_eq!(local_member_delay_ms(&r, "me"), 0);
        let only_group = record("g", vec![delay(MemberKind::Group, "me", 90)]);
        assert_eq!(local_member_delay_ms(&only_group, "me"), 0);
    }

    #[test]
    fn local_delay_is_zero_without_an_entry() {
        let none = record("g", Vec::new());
        assert_eq!(local_member_delay_ms(&none, "me"), 0);
        let others = record("g", vec![delay(MemberKind::Device, "other", 55)]);
        assert_eq!(local_member_delay_ms(&others, "me"), 0);
    }

    #[test]
    fn render_at_adds_the_member_delay_to_offset_and_leader() {
        let anchor = std::time::Instant::now();
        let base = receiver_render_at(anchor, 30, 200, 0, 0);
        assert_eq!(base, anchor + std::time::Duration::from_millis(230));
        let delayed = receiver_render_at(anchor, 30, 200, 40, 0);
        assert_eq!(delayed, anchor + std::time::Duration::from_millis(270));
        assert_eq!(delayed - base, std::time::Duration::from_millis(40));
    }

    fn frame(
        pts: u64,
        seq: u64,
        payload: Vec<u8>,
    ) -> evo_plugin_sdk::contract::AudioFrameReceived {
        evo_plugin_sdk::contract::AudioFrameReceived {
            from_device_id: "src".to_string(),
            group_id: "g".to_string(),
            sequence: seq,
            presentation_time_ms: pts,
            codec: "pcm_s16_le".to_string(),
            rate_hz: 48_000,
            channels: 2,
            payload,
            wire_recv_ns: 0,
        }
    }

    #[test]
    fn a_stored_delay_holds_the_frame_back_by_that_much() {
        let anchor = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let mk = || {
            std::collections::VecDeque::from([frame(
                1_000,
                1,
                vec![1, 2, 3, 4],
            )])
        };
        // offset 0 + leader 200: due at +200 with no delay.
        let mut q = mk();
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            0,
            0,
            anchor + ms(199)
        )
        .is_none());
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            0,
            0,
            anchor + ms(200)
        )
        .is_some());
        // With a stored 40 ms the same frame is not due until +240.
        let mut q = mk();
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            40,
            0,
            anchor + ms(200)
        )
        .is_none());
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            40,
            0,
            anchor + ms(239)
        )
        .is_none());
        assert_eq!(q.len(), 1, "a frame not yet due stays queued");
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            40,
            0,
            anchor + ms(240)
        )
        .is_some());
        assert!(q.is_empty());
    }

    #[test]
    fn the_due_frame_leaves_with_its_pcm_bytes_as_queued() {
        let anchor = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let pcm: Vec<u8> = (0..=255u8).cycle().take(1920 * 4).collect();
        let mut q = std::collections::VecDeque::from([
            frame(1_000, 1, pcm.clone()),
            frame(1_020, 2, vec![9; 8]),
        ]);
        let out =
            take_due_frame(&mut q, anchor, 1_000, 200, 40, 0, anchor + ms(240))
                .expect("due");
        assert_eq!(out.payload, pcm);
        assert_eq!(out.sequence, 1);
        assert_eq!(out.presentation_time_ms, 1_000);
        // Frame 2 follows 20 ms later and is held by the same delay.
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            40,
            0,
            anchor + ms(259)
        )
        .is_none());
        let next =
            take_due_frame(&mut q, anchor, 1_000, 200, 40, 0, anchor + ms(260))
                .expect("due");
        assert_eq!(next.payload, vec![9; 8]);
    }

    /// The renderer hands the frame's own bytes to ALSA: the write
    /// argument is the frame payload as dequeued, with no copy
    /// that could pad, trim or rewrite it.
    #[test]
    fn the_receiver_writes_the_dequeued_payload_verbatim() {
        let src = include_str!("lib.rs");
        let task = &src[src.find("async fn run_receiver_task(").unwrap()..];
        let task = &task[..task.find("/// ALSA playback handle.").unwrap()];
        assert_eq!(task.matches("render.write(&frame.payload)").count(), 1);
        assert!(!task.contains("frame.payload ="));
        assert!(!task.contains("frame.payload.push"));
        assert!(!task.contains("frame.payload.truncate"));
        assert!(!task.contains("frame.payload.extend"));
        let flat = task.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains(
            "take_due_frame( &mut queue, anchor_l, anchor_p, leader, \
             member_delay, parent_delay, now, )"
        ));
        assert!(flat.contains("let member_delay = member_delay_ms.load("));
    }

    struct FakeSubstrate {
        groups: std::sync::Mutex<Result<Vec<GroupRecord>, ()>>,
        list_all_fails: std::sync::atomic::AtomicBool,
        role_tx: tokio::sync::broadcast::Sender<
            evo_plugin_sdk::multiroom_substrate::RoleChange,
        >,
        group_tx: tokio::sync::broadcast::Sender<
            evo_plugin_sdk::multiroom_substrate::GroupChange,
        >,
    }

    impl FakeSubstrate {
        fn new(groups: Vec<GroupRecord>) -> Self {
            Self {
                groups: std::sync::Mutex::new(Ok(groups)),
                list_all_fails: std::sync::atomic::AtomicBool::new(false),
                role_tx: tokio::sync::broadcast::channel(4).0,
                group_tx: tokio::sync::broadcast::channel(4).0,
            }
        }
        fn set(&self, groups: Vec<GroupRecord>) {
            *self.groups.lock().unwrap() = Ok(groups);
        }
        fn fail(&self) {
            *self.groups.lock().unwrap() = Err(());
        }
        fn read(&self) -> Result<Vec<GroupRecord>, MultiroomSubstrateError> {
            self.groups
                .lock()
                .unwrap()
                .clone()
                .map_err(|()| MultiroomSubstrateError::NotConfigured)
        }
    }

    type Fut<'a, T> = std::pin::Pin<
        Box<
            dyn Future<Output = Result<T, MultiroomSubstrateError>> + Send + 'a,
        >,
    >;

    impl MultiroomSubstrateHandle for FakeSubstrate {
        fn get_role<'a>(&'a self, _d: &'a str) -> Fut<'a, SubstrateRole> {
            Box::pin(async { Ok(SubstrateRole::Receiver) })
        }
        fn list_explicit_roles(&self) -> Fut<'_, Vec<(String, SubstrateRole)>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn subscribe_role_changes(&self) -> RoleChangeReceiver {
            RoleChangeReceiver(self.role_tx.subscribe())
        }
        fn get_group<'a>(
            &'a self,
            _g: &'a str,
        ) -> Fut<'a, Option<GroupRecord>> {
            Box::pin(async { Ok(None) })
        }
        fn list_groups(&self) -> Fut<'_, Vec<GroupRecord>> {
            Box::pin(async move {
                if self.list_all_fails.load(Ordering::Relaxed) {
                    return Err(MultiroomSubstrateError::NotConfigured);
                }
                self.read()
            })
        }
        fn list_groups_for_device<'a>(
            &'a self,
            d: &'a str,
        ) -> Fut<'a, Vec<GroupRecord>> {
            Box::pin(async move {
                self.read().map(|all| {
                    all.into_iter()
                        .filter(|g| g.members.iter().any(|m| m == d))
                        .collect()
                })
            })
        }
        fn subscribe_group_changes(&self) -> GroupChangeReceiver {
            GroupChangeReceiver(self.group_tx.subscribe())
        }
    }

    fn handle_of(f: &Arc<FakeSubstrate>) -> Arc<dyn MultiroomSubstrateHandle> {
        Arc::clone(f) as Arc<dyn MultiroomSubstrateHandle>
    }

    #[tokio::test]
    async fn the_slot_takes_the_stored_delay_when_the_group_is_read() {
        let fake = Arc::new(FakeSubstrate::new(vec![record(
            "g",
            vec![delay(MemberKind::Device, "me", 40)],
        )]));
        let slot = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let (gid, members, _) =
            resolve_local_group_state(&handle_of(&fake), "me", &slot, &parent)
                .await;
        assert_eq!(gid.as_deref(), Some("g"));
        assert_eq!(members.len(), 2);
        assert_eq!(slot.load(Ordering::Relaxed), 40);
    }

    #[tokio::test]
    async fn an_updated_group_moves_the_slot_to_the_new_delay() {
        let fake = Arc::new(FakeSubstrate::new(vec![record(
            "g",
            vec![delay(MemberKind::Device, "me", 40)],
        )]));
        let slot = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let h = handle_of(&fake);
        resolve_local_group_state(&h, "me", &slot, &parent).await;
        assert_eq!(slot.load(Ordering::Relaxed), 40);
        fake.set(vec![record(
            "g",
            vec![delay(MemberKind::Device, "me", 125)],
        )]);
        resolve_local_group_state(&h, "me", &slot, &parent).await;
        assert_eq!(slot.load(Ordering::Relaxed), 125);
        // The delay goes back to 0 when the entry reads 0 or is gone.
        fake.set(vec![record("g", vec![delay(MemberKind::Device, "me", 0)])]);
        resolve_local_group_state(&h, "me", &slot, &parent).await;
        assert_eq!(slot.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_group_entry_with_this_device_id_does_not_reach_the_slot() {
        let fake = Arc::new(FakeSubstrate::new(vec![record(
            "g",
            vec![delay(MemberKind::Group, "me", 90)],
        )]));
        let slot = AtomicU64::new(7);
        let parent = AtomicU64::new(0);
        resolve_local_group_state(&handle_of(&fake), "me", &slot, &parent)
            .await;
        assert_eq!(slot.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_deleted_group_sets_the_slot_to_zero() {
        let fake = Arc::new(FakeSubstrate::new(vec![record(
            "g",
            vec![delay(MemberKind::Device, "me", 40)],
        )]));
        let slot = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let h = handle_of(&fake);
        resolve_local_group_state(&h, "me", &slot, &parent).await;
        assert_eq!(slot.load(Ordering::Relaxed), 40);
        fake.set(Vec::new());
        let (gid, _, _) =
            resolve_local_group_state(&h, "me", &slot, &parent).await;
        assert!(gid.is_none());
        assert_eq!(slot.load(Ordering::Relaxed), 0);
        // A failed read clears it too: no group is engaged.
        fake.set(vec![record("g", vec![delay(MemberKind::Device, "me", 40)])]);
        resolve_local_group_state(&h, "me", &slot, &parent).await;
        assert_eq!(slot.load(Ordering::Relaxed), 40);
        fake.fail();
        resolve_local_group_state(&h, "me", &slot, &parent).await;
        assert_eq!(slot.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn the_initial_engagement_reads_the_delay_into_the_slot() {
        let fake = Arc::new(FakeSubstrate::new(vec![record(
            "g",
            vec![delay(MemberKind::Device, "me", 40)],
        )]));
        let slot = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let cfg = PluginConfig::default();
        let (_, gid, _, _) = resolve_initial_engagement(
            Some(&handle_of(&fake)),
            "me",
            &cfg,
            &slot,
            &parent,
        )
        .await;
        assert_eq!(gid.as_deref(), Some("g"));
        assert_eq!(slot.load(Ordering::Relaxed), 40);
    }

    /// Every path that reads the local group for an engagement
    /// hands the slot to the reader; the slot is also what the
    /// receiver spawn receives.
    #[test]
    fn every_group_read_publishes_the_delay_slot() {
        let src = include_str!("lib.rs");
        let body = &src[..src.find("#[cfg(test)]\nmod tests").unwrap()];
        assert_eq!(
            body.matches("&ctx.member_delay_ms,\n").count(),
            3,
            "role event, group event and recovery pass the slot"
        );
        assert!(body.contains("&self.member_delay_ms,"));
        assert!(body.contains(
            "let member_delay_ms = Arc::clone(&ctx.member_delay_ms);"
        ));
    }

    // ---- parent group delay in the render time ----

    /// A group the local device is not in, holding delays for the
    /// groups that are its members.
    fn parent_record(
        group_id: &str,
        delays: Vec<MemberDelayRecord>,
    ) -> GroupRecord {
        GroupRecord {
            group_id: group_id.to_string(),
            display_name: "House".to_string(),
            members: vec!["far".to_string()],
            pinned_source_host: None,
            leader_ms: 200,
            modified_at_ms: 0,
            member_delays: delays,
        }
    }

    #[test]
    fn a_parent_delay_of_40_moves_render_at_by_40() {
        let anchor = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let base = receiver_render_at(anchor, 30, 200, 0, 0);
        let with_parent = receiver_render_at(anchor, 30, 200, 0, 40);
        assert_eq!(with_parent, anchor + ms(270));
        assert_eq!(with_parent - base, ms(40));
    }

    #[test]
    fn the_device_delay_and_the_parent_delay_both_stay_in_the_sum() {
        let anchor = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let base = receiver_render_at(anchor, 30, 200, 0, 0);
        let both = receiver_render_at(anchor, 30, 200, 10, 40);
        assert_eq!(both - base, ms(50));
        assert_eq!(both, anchor + ms(280));
        // Neither term replaces the other.
        assert_eq!(receiver_render_at(anchor, 30, 200, 10, 0) - base, ms(10));
        assert_eq!(receiver_render_at(anchor, 30, 200, 0, 40) - base, ms(40));
    }

    #[test]
    fn a_parent_delay_holds_the_frame_back_by_that_much() {
        let anchor = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let mk = || {
            std::collections::VecDeque::from([frame(
                1_000,
                1,
                vec![1, 2, 3, 4],
            )])
        };
        // Device 10 + parent 40 on leader 200: due at +250.
        let mut q = mk();
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            10,
            40,
            anchor + ms(249)
        )
        .is_none());
        assert_eq!(q.len(), 1, "a frame not yet due stays queued");
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            10,
            40,
            anchor + ms(250)
        )
        .is_some());
        // The parent delay alone holds it past the device-only time.
        let mut q = mk();
        assert!(take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            0,
            40,
            anchor + ms(200)
        )
        .is_none());
    }

    #[test]
    fn the_due_frame_keeps_its_pcm_bytes_under_both_delays() {
        let anchor = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let pcm: Vec<u8> = (0..=255u8).cycle().take(1920 * 4).collect();
        let mut q = std::collections::VecDeque::from([
            frame(1_000, 1, pcm.clone()),
            frame(1_020, 2, vec![9; 8]),
        ]);
        let out = take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            10,
            40,
            anchor + ms(250),
        )
        .expect("due");
        assert_eq!(out.payload, pcm);
        assert_eq!(out.sequence, 1);
        assert_eq!(out.presentation_time_ms, 1_000);
        let next = take_due_frame(
            &mut q,
            anchor,
            1_000,
            200,
            10,
            40,
            anchor + ms(270),
        )
        .expect("due");
        assert_eq!(next.payload, vec![9; 8]);
    }

    #[test]
    fn the_parent_delay_is_the_group_entry_for_this_devices_group() {
        let own = record("g", vec![delay(MemberKind::Device, "me", 10)]);
        let parent =
            parent_record("p", vec![delay(MemberKind::Group, "g", 40)]);
        assert_eq!(parent_group_delay_ms(&[own, parent], "g"), 40);
    }

    #[test]
    fn a_missing_parent_adds_nothing() {
        let own = record("g", vec![delay(MemberKind::Device, "me", 10)]);
        assert_eq!(parent_group_delay_ms(&[own.clone()], "g"), 0);
        assert_eq!(parent_group_delay_ms(&[], "g"), 0);
        // A parent that stores a delay only for some other group.
        let other = parent_record("p", vec![delay(MemberKind::Group, "h", 40)]);
        assert_eq!(parent_group_delay_ms(&[own, other], "g"), 0);
    }

    #[test]
    fn a_group_entry_with_this_devices_id_is_not_a_parent_delay() {
        let own = record("g", vec![delay(MemberKind::Device, "me", 10)]);
        let parent =
            parent_record("p", vec![delay(MemberKind::Group, "me", 90)]);
        assert_eq!(parent_group_delay_ms(&[own, parent], "g"), 0);
    }

    #[test]
    fn a_device_entry_with_the_group_id_is_not_a_parent_delay() {
        let own = record("g", vec![delay(MemberKind::Device, "me", 10)]);
        let parent =
            parent_record("p", vec![delay(MemberKind::Device, "g", 90)]);
        assert_eq!(parent_group_delay_ms(&[own, parent], "g"), 0);
    }

    #[test]
    fn the_group_own_record_is_not_its_own_parent() {
        let own = record("g", vec![delay(MemberKind::Group, "g", 90)]);
        assert_eq!(parent_group_delay_ms(&[own], "g"), 0);
    }

    #[test]
    fn two_parent_entries_add_nothing_and_are_not_summed() {
        let own = record("g", vec![delay(MemberKind::Device, "me", 10)]);
        let p1 = parent_record("p1", vec![delay(MemberKind::Group, "g", 40)]);
        let p2 = parent_record("p2", vec![delay(MemberKind::Group, "g", 25)]);
        assert_eq!(
            parent_group_delay_ms(&[own.clone(), p1.clone(), p2], "g"),
            0
        );
        // Two entries on one record read the same way.
        let twice = parent_record(
            "p",
            vec![
                delay(MemberKind::Group, "g", 40),
                delay(MemberKind::Group, "g", 25),
            ],
        );
        assert_eq!(parent_group_delay_ms(&[own.clone(), twice], "g"), 0);
        // One of them alone is taken.
        assert_eq!(parent_group_delay_ms(&[own, p1], "g"), 40);
    }

    fn own_and_parent(parent_ms: u32) -> Vec<GroupRecord> {
        vec![
            record("g", vec![delay(MemberKind::Device, "me", 10)]),
            parent_record("p", vec![delay(MemberKind::Group, "g", parent_ms)]),
        ]
    }

    #[tokio::test]
    async fn the_parent_slot_takes_the_stored_parent_delay_on_the_group_read() {
        let fake = Arc::new(FakeSubstrate::new(own_and_parent(40)));
        let member = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let (gid, _, _) = resolve_local_group_state(
            &handle_of(&fake),
            "me",
            &member,
            &parent,
        )
        .await;
        assert_eq!(gid.as_deref(), Some("g"), "the device's own group stays");
        assert_eq!(member.load(Ordering::Relaxed), 10);
        assert_eq!(parent.load(Ordering::Relaxed), 40);
    }

    #[tokio::test]
    async fn the_parent_slot_follows_an_updated_and_a_deleted_parent() {
        let fake = Arc::new(FakeSubstrate::new(own_and_parent(40)));
        let member = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let h = handle_of(&fake);
        resolve_local_group_state(&h, "me", &member, &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 40);
        fake.set(own_and_parent(125));
        resolve_local_group_state(&h, "me", &member, &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 125);
        fake.set(vec![record("g", vec![delay(MemberKind::Device, "me", 10)])]);
        resolve_local_group_state(&h, "me", &member, &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 0);
        assert_eq!(member.load(Ordering::Relaxed), 10);
    }

    #[tokio::test]
    async fn the_parent_slot_is_zero_with_no_group_or_a_failed_read() {
        let fake = Arc::new(FakeSubstrate::new(own_and_parent(40)));
        let member = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let h = handle_of(&fake);
        resolve_local_group_state(&h, "me", &member, &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 40);
        // The device's own group is gone; the parent stays listed.
        fake.set(vec![parent_record(
            "p",
            vec![delay(MemberKind::Group, "g", 40)],
        )]);
        let (gid, _, _) =
            resolve_local_group_state(&h, "me", &member, &parent).await;
        assert!(gid.is_none());
        assert_eq!(parent.load(Ordering::Relaxed), 0);
        fake.set(own_and_parent(40));
        resolve_local_group_state(&h, "me", &member, &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 40);
        fake.fail();
        resolve_local_group_state(&h, "me", &member, &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn the_initial_engagement_reads_the_parent_delay_into_the_slot() {
        let fake = Arc::new(FakeSubstrate::new(own_and_parent(40)));
        let member = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let cfg = PluginConfig::default();
        let (_, gid, _, _) = resolve_initial_engagement(
            Some(&handle_of(&fake)),
            "me",
            &cfg,
            &member,
            &parent,
        )
        .await;
        assert_eq!(gid.as_deref(), Some("g"));
        assert_eq!(parent.load(Ordering::Relaxed), 40);
    }

    #[tokio::test]
    async fn a_failed_initial_read_clears_the_parent_slot() {
        let fake = Arc::new(FakeSubstrate::new(own_and_parent(40)));
        let member = AtomicU64::new(0);
        let parent = AtomicU64::new(0);
        let cfg = PluginConfig::default();
        let h = handle_of(&fake);
        resolve_initial_engagement(Some(&h), "me", &cfg, &member, &parent)
            .await;
        assert_eq!(parent.load(Ordering::Relaxed), 40);
        fake.fail();
        resolve_initial_engagement(Some(&h), "me", &cfg, &member, &parent)
            .await;
        assert_eq!(parent.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_failed_read_of_all_groups_clears_the_parent_slot() {
        let fake = Arc::new(FakeSubstrate::new(own_and_parent(40)));
        let parent = AtomicU64::new(0);
        let h = handle_of(&fake);
        refresh_parent_delay_for_device(&h, "me", &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 40);
        // The device's own group still reads; only the full list fails.
        fake.list_all_fails.store(true, Ordering::Relaxed);
        refresh_parent_delay_for_device(&h, "me", &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn an_event_for_the_parent_group_alone_refreshes_the_parent_slot() {
        let fake = Arc::new(FakeSubstrate::new(own_and_parent(40)));
        let parent = AtomicU64::new(0);
        let h = handle_of(&fake);
        refresh_parent_delay_for_device(&h, "me", &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 40);
        fake.set(own_and_parent(55));
        refresh_parent_delay_for_device(&h, "me", &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 55);
        fake.fail();
        refresh_parent_delay_for_device(&h, "me", &parent).await;
        assert_eq!(parent.load(Ordering::Relaxed), 0);
    }

    /// The parent slot rides every read the device slot rides, the
    /// receiver spawn receives it, and a group event the local
    /// device is not in refreshes it before the event is dropped.
    #[test]
    fn the_parent_slot_is_wired_to_every_read_and_the_receiver() {
        let src = include_str!("lib.rs");
        let body = &src[..src.find("#[cfg(test)]\nmod tests").unwrap()];
        assert_eq!(
            body.matches("&ctx.parent_delay_ms,\n").count(),
            4,
            "role event, group event, recovery and the dropped group event"
        );
        assert!(body.contains("&self.parent_delay_ms,"));
        assert!(body
            .contains("parent_delay_ms: Arc::clone(&self.parent_delay_ms),"));
        assert!(body.contains(
            "let parent_delay_ms = Arc::clone(&ctx.parent_delay_ms);"
        ));
        let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains(
            "take_due_frame( &mut queue, anchor_l, anchor_p, leader, \
             member_delay, parent_delay, now, )"
        ));
        assert!(flat.contains("let parent_delay = parent_delay_ms.load("));
        let evt = &flat[flat.find("async fn handle_group_event(").unwrap()..];
        let evt = &evt[evt.find("if !affects_local {").unwrap()..];
        let evt = &evt[..evt.find("return;").unwrap()];
        assert!(evt.contains("refresh_parent_delay_for_device("));
    }
}
