// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0

//! Runtime supervisor for the network plane.
//!
//! The supervisor is a background loop that runs alongside the
//! plugin's request-handling. It watches link state, reaches
//! upstream connectivity probes, detects captive portals, and on
//! full-loss raises an open critical-recovery hotspot so an
//! operator can recover the device without physical access.
//! When the previously-configured STA's BSS comes back into
//! range, the supervisor tears the hotspot down and re-applies
//! the operator's intent.
//!
//! Loop shape:
//!
//! 1. Tick every `interval_ms` (default 10 s; configurable via
//!    `EVO_NETWORK_SUPERVISOR_INTERVAL_MS`).
//! 2. Compose a [`SupervisorObservations`] snapshot from the
//!    NetworkManager connectivity surface + a `curl` reachability
//!    probe (RFC 8910 / HTTP 204 style).
//! 3. Drive the `SupervisorState` state machine; publish the
//!    new [`SupervisorView`] on a `tokio::sync::watch` channel so
//!    wire-op handlers and reactive subscribers read consistent
//!    state.
//! 4. On `Offline` persisting longer than `critical_grace_ms`,
//!    trigger critical-recovery action (caller-supplied). On
//!    return-from-`Offline`, trigger the STA-restore action.
//!
//! All I/O is routed through the `PrivilegedExec` dispatchers
//! the plugin holds; the supervisor never spawns commands
//! directly. The probe / recovery actions are passed in as boxed
//! futures so unit tests can substitute deterministic fakes.

use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

/// Reachability state surfaced to operators + reactive
/// subscribers. The state machine derives this from
/// [`SupervisorObservations`] every tick.
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ReachabilityState {
    /// No probe outcome yet (supervisor just started).
    #[default]
    Unknown,
    /// Gateway reachable AND connectivity probe returned HTTP
    /// 204 (no redirect) — full internet reachability.
    Online,
    /// Gateway reachable AND connectivity probe redirected to a
    /// portal — operator authentication required.
    Portal,
    /// Gateway reachable AND connectivity probe failed or
    /// returned a non-204 non-redirect (intranet-only / DNS
    /// flake / upstream issue) — local services work, internet
    /// does not.
    Limited,
    /// No usable uplink: STA not associated AND no Ethernet
    /// carrier, OR every probe failed to reach the gateway.
    Offline,
}

impl ReachabilityState {
    /// `true` when the link is healthy enough to drop a
    /// critical-recovery hotspot.
    pub fn is_serviceable(&self) -> bool {
        matches!(self, ReachabilityState::Online | ReachabilityState::Limited)
    }
}

/// Compact diagnostic snapshot the supervisor records on every
/// tick. Drives the state machine and surfaces on the wire-op
/// status verb so operators can debug without enabling trace
/// logging.
#[derive(Debug, Clone, Serialize, Default)]
pub struct SupervisorObservations {
    /// `nmcli general connectivity` result (`full` / `limited` /
    /// `portal` / `none` / `unknown`).
    pub nm_connectivity: Option<String>,
    /// HTTP status code from the connectivity probe (typically
    /// 204 when online, 200/301/302 on captive-portal redirect,
    /// `None` on probe failure).
    pub probe_http_code: Option<u16>,
    /// Effective URL the connectivity probe ended at — when this
    /// differs from the probe target, a captive portal is
    /// likely intercepting traffic.
    pub probe_effective_url: Option<String>,
    /// `true` when an Ethernet device reports a non-zero carrier
    /// state. Lets the state machine distinguish "Wi-Fi down,
    /// Ethernet up" from "everything down".
    pub ethernet_carrier_up: bool,
    /// `true` when at least one Wi-Fi device reports `connected`
    /// in the iw link probe.
    pub wifi_associated: bool,
    /// `true` when NetworkManager itself holds a non-loopback
    /// device in a `connected` state — that is, when NM has an
    /// uplink of its own to score.
    ///
    /// `nm_connectivity` is a verdict about the devices NM
    /// manages, and nothing else. A host can carry traffic on an
    /// interface NM was configured never to touch — Debian's
    /// `[ifupdown] managed=false` beside an `iface … inet dhcp`
    /// stanza leaves the cable to dhcpcd — and NM then answers
    /// `none` because it manages no uplink, not because the host
    /// is unreachable. This flag is what lets
    /// [`classify_reachability`] tell those two apart.
    pub nm_managed_uplink: bool,
}

/// Captive-portal info recorded when the supervisor detects a
/// redirect. Surfaces via the reactive subject so a UI can prompt
/// the operator to authenticate.
#[derive(Debug, Clone, Serialize, Default)]
pub struct PortalInfo {
    /// URL the connectivity probe was redirected to.
    pub portal_url: String,
    /// First instant at which the portal was observed.
    #[serde(skip)]
    pub since: Option<Instant>,
}

/// Public view of the supervisor's current state. Returned to
/// wire-op callers + emitted on the reactive subject every time
/// the state advances.
#[derive(Debug, Clone, Serialize, Default)]
pub struct SupervisorView {
    /// Current reachability classification.
    pub reachability: ReachabilityState,
    /// Most recent observations snapshot.
    pub last_observations: SupervisorObservations,
    /// Set when [`Self::reachability`] is `Portal`.
    pub portal: Option<PortalInfo>,
    /// `true` when the supervisor has raised the critical-
    /// recovery hotspot in response to a sustained `Offline`
    /// state.
    pub critical_recovery_active: bool,
    /// Number of consecutive ticks the supervisor has observed
    /// the current reachability state. Used to gate the
    /// critical-recovery trigger.
    pub state_ticks: u32,
    /// `true` once the supervisor has observed at least one
    /// serviceable reachability transition since it started.
    /// Distinguishes boot-transient no-carrier ("interface has
    /// never come up") from post-run-time carrier loss
    /// ("interface went down after being up"). When `false` the
    /// critical-recovery trigger applies `boot_transient_grace_ms`
    /// instead of `critical_grace_ms` so slow-autoneg NICs
    /// finishing bring-up do not trip a spurious recovery.
    pub ever_serviceable: bool,
}

/// Connectivity-probe mode. Selects what the on-trigger
/// `probe_observations` does with the HTTP-reachability leg of
/// the connectivity verdict. Default is `Off` per the connectivity-check redesign: the
/// audio reference distribution does not phone any third-party
/// endpoint without operator opt-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeKind {
    /// No HTTP reachability probe runs. The connectivity verdict
    /// derives from rtnetlink carrier + NM connectivity verdict +
    /// Wi-Fi association alone. `internet_reachable` on the
    /// published subject reports `None`.
    Off,
    /// TLS probe against an operator-configured self-hosted
    /// endpoint (typically `https://<operator-owned>/healthz`).
    /// No plaintext, no third-party endpoint exposure.
    HttpsSelfHosted,
    /// Plaintext HTTP probe against an operator-configured
    /// captive-portal-detection endpoint. Opt-in for the
    /// Wi-Fi-join captive-portal flow only.
    CaptivePortalDetection,
}

/// Configuration for the supervisor task. Each field is
/// overridable via `EVO_NETWORK_SUPERVISOR_*` env vars.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Tick period in milliseconds for the supervisor's safety
    /// tick (the polling-source cadence is governed separately
    /// per the connectivity-check redesign). Default 60 000 ms; min 1000.
    pub interval_ms: u64,
    /// How long the supervisor must observe `Offline` before
    /// firing the critical-recovery action. Default 30 000 ms.
    ///
    /// Applies only after the supervisor has observed at least
    /// one serviceable transition (see `ever_serviceable`). Before
    /// the first serviceable observation the state machine treats
    /// the observed `Offline` as a boot-transient state — an interface
    /// that has never come up cannot be said to have "gone down" — and
    /// applies `boot_transient_grace_ms` instead so a slow-autoneg NIC
    /// or a wireless interface still finishing association gets time
    /// to complete without a spurious critical-recovery firing.
    pub critical_grace_ms: u64,
    /// Grace applied to sustained `Offline` when the supervisor has
    /// not yet observed any serviceable state (i.e. we are still in
    /// the boot-transient window since the supervisor's own start).
    /// Default 300 000 ms (5 minutes) — long enough for typical
    /// Ethernet autoneg + Wi-Fi association on slow SBC hardware, but
    /// still short enough that a genuinely offline device eventually
    /// gets its recovery hotspot raised.
    pub boot_transient_grace_ms: u64,
    /// How long the supervisor must observe `Online` / `Limited`
    /// after a critical-recovery before firing the STA-restore
    /// action. Default 15 000 ms.
    pub restore_grace_ms: u64,
    /// What kind of HTTP-reachability probe (if any) runs on
    /// connectivity-classification triggers. Default `Off` per
    /// the connectivity-check redesign.
    pub probe_kind: ProbeKind,
    /// URL for the connectivity probe. Required when `probe_kind`
    /// is not `Off`. Default `None` (no third-party endpoint
    /// baked into the distribution; operators configuring a
    /// probe mode also configure their endpoint).
    pub probe_url: Option<String>,
    /// Cold-start window: time since the last non-polling source
    /// event during which the polling source's `PeriodicTick` is
    /// honoured as the supervisor's trigger. Beyond this window
    /// the polling source remains admitted (so a sudden loss of
    /// all event sources still gets a fallback probe) but its
    /// `PeriodicTick` events are filtered when an event source
    /// has fired recently. Default 30 000 ms per the connectivity-check redesign.
    pub cold_start_window_ms: u64,
}

impl SupervisorConfig {
    /// Load env-overridable defaults.
    pub fn from_env() -> Self {
        let interval_ms = std::env::var("EVO_NETWORK_SUPERVISOR_INTERVAL_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v >= 1000)
            .unwrap_or(60_000);
        let critical_grace_ms =
            std::env::var("EVO_NETWORK_SUPERVISOR_CRITICAL_GRACE_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v >= 1000)
                .unwrap_or(30_000);
        let boot_transient_grace_ms =
            std::env::var("EVO_NETWORK_SUPERVISOR_BOOT_TRANSIENT_GRACE_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v >= 1000)
                .unwrap_or(300_000);
        let restore_grace_ms =
            std::env::var("EVO_NETWORK_SUPERVISOR_RESTORE_GRACE_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v >= 1000)
                .unwrap_or(15_000);
        let probe_kind =
            match std::env::var("EVO_NETWORK_SUPERVISOR_PROBE_KIND")
                .ok()
                .as_deref()
                .map(str::trim)
            {
                Some("https_self_hosted") => ProbeKind::HttpsSelfHosted,
                Some("captive_portal_detection") => {
                    ProbeKind::CaptivePortalDetection
                }
                // Anything else, including unset, empty, or "off",
                // resolves to Off — the secure default per the connectivity-check redesign.
                _ => ProbeKind::Off,
            };
        let probe_url = std::env::var("EVO_NETWORK_SUPERVISOR_PROBE_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let cold_start_window_ms =
            std::env::var("EVO_NETWORK_SUPERVISOR_COLD_START_WINDOW_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v >= 1000)
                .unwrap_or(30_000);
        Self {
            interval_ms,
            critical_grace_ms,
            boot_transient_grace_ms,
            restore_grace_ms,
            probe_kind,
            probe_url,
            cold_start_window_ms,
        }
    }
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

/// Pure classifier — takes one observations snapshot, returns
/// the reachability classification. Extracted as a free function
/// so unit tests exercise the rules without a running task.
pub fn classify_reachability(
    obs: &SupervisorObservations,
) -> ReachabilityState {
    // No uplink at all: nothing to classify but offline.
    let has_uplink = obs.ethernet_carrier_up || obs.wifi_associated;
    if !has_uplink {
        return ReachabilityState::Offline;
    }
    // NM's own verdict takes priority when it is concrete.
    if let Some(c) = obs.nm_connectivity.as_deref() {
        match c {
            "full" => return ReachabilityState::Online,
            "portal" => return ReachabilityState::Portal,
            "limited" => return ReachabilityState::Limited,
            // `none` is only a verdict when NM has an uplink of
            // its own to score. Reaching this line means the floor
            // above already found a carrier or an association, so
            // when NM holds no connected device the two disagree
            // about the same host — and NM is the one that cannot
            // see the interface. A cable another manager owns is
            // still a cable. Fall through to the probe rather than
            // calling a working uplink Offline on the word of a
            // manager that is not carrying it.
            "none" if obs.nm_managed_uplink => {
                return ReachabilityState::Offline
            }
            _ => {}
        }
    }
    // Curl-probe classification: 204 is online; any redirect
    // away from the probe URL implies a captive portal; other
    // codes mean limited connectivity.
    let probe_changed = matches!(
        (obs.probe_effective_url.as_deref(), obs.probe_http_code),
        (Some(_), Some(c)) if c != 204
    );
    if probe_changed {
        return ReachabilityState::Portal;
    }
    match obs.probe_http_code {
        Some(204) => ReachabilityState::Online,
        Some(_) => ReachabilityState::Limited,
        None => ReachabilityState::Limited,
    }
}

/// Decision the supervisor reaches after applying the state
/// machine to one fresh observation. The plugin's task body
/// invokes the matching action callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorDecision {
    /// State advanced but no recovery action is needed.
    NoAction,
    /// Trigger critical-recovery hotspot. Caller invokes its
    /// recovery callback.
    RaiseCriticalRecovery,
    /// Tear the recovery hotspot down + re-apply the operator's
    /// intent. Caller invokes its restore callback.
    RestoreSta,
}

/// Apply the state-machine rules: update the view from the new
/// observations + last view, and decide whether to raise a
/// critical-recovery hotspot or restore STA.
pub fn step(
    prev: &SupervisorView,
    obs: SupervisorObservations,
    config: &SupervisorConfig,
) -> (SupervisorView, SupervisorDecision) {
    let reachability = classify_reachability(&obs);
    let state_ticks = if reachability == prev.reachability {
        prev.state_ticks.saturating_add(1)
    } else {
        1
    };
    let mut portal = prev.portal.clone();
    if reachability == ReachabilityState::Portal {
        let url = obs.probe_effective_url.clone().unwrap_or_default();
        portal = Some(PortalInfo {
            portal_url: url,
            since: portal.and_then(|p| p.since).or(Some(Instant::now())),
        });
    } else {
        portal = None;
    }

    // Track whether the supervisor has EVER observed a serviceable
    // reachability transition since starting. This distinguishes:
    //
    //   (a) Boot-transient no-carrier — interface has never come up
    //       yet since supervisor start; an in-progress NIC autoneg
    //       or Wi-Fi association is not a "critical" state and MUST
    //       NOT trigger the fallback hotspot on a normal grace window.
    //
    //   (b) Post-run-time no-carrier — interface came up, ran, then
    //       lost carrier; this IS a genuine recovery signal and the
    //       standard `critical_grace_ms` applies.
    //
    // See `ever_serviceable` field docstring.
    let ever_serviceable =
        prev.ever_serviceable || reachability.is_serviceable();

    // Critical-recovery trigger: Offline persisting longer than
    // the grace window AND no recovery already active. When the
    // supervisor has never observed a serviceable state we apply
    // the longer `boot_transient_grace_ms` so slow-autoneg NICs
    // complete before a spurious recovery fires.
    let ticks_per_grace = ticks_to_cover(state_ticks, &reachability, config);
    let effective_grace_ms = if ever_serviceable {
        config.critical_grace_ms
    } else {
        config.boot_transient_grace_ms
    };
    let mut decision = SupervisorDecision::NoAction;
    let mut critical = prev.critical_recovery_active;
    if !critical
        && reachability == ReachabilityState::Offline
        && ticks_per_grace.offline_ms >= effective_grace_ms
    {
        decision = SupervisorDecision::RaiseCriticalRecovery;
        critical = true;
    } else if critical
        && reachability.is_serviceable()
        && ticks_per_grace.serviceable_ms >= config.restore_grace_ms
    {
        decision = SupervisorDecision::RestoreSta;
        critical = false;
    }

    let view = SupervisorView {
        reachability,
        last_observations: obs,
        portal,
        critical_recovery_active: critical,
        state_ticks,
        ever_serviceable,
    };
    (view, decision)
}

/// Grace-window accounting helper. Returns the cumulative time
/// the supervisor has spent in the current reachability class so
/// the state machine can compare against the configured grace
/// windows without needing wall-clock readings inside the
/// classifier.
struct GraceTimings {
    offline_ms: u64,
    serviceable_ms: u64,
}

fn ticks_to_cover(
    state_ticks: u32,
    state: &ReachabilityState,
    config: &SupervisorConfig,
) -> GraceTimings {
    let elapsed = u64::from(state_ticks).saturating_mul(config.interval_ms);
    GraceTimings {
        offline_ms: if matches!(state, ReachabilityState::Offline) {
            elapsed
        } else {
            0
        },
        serviceable_ms: if state.is_serviceable() { elapsed } else { 0 },
    }
}

/// Action closures the supervisor task drives every tick. The
/// shapes are `Arc<dyn Fn>` returning boxed futures so the task
/// stays `Send + 'static` and the plugin's `Plugin::load` can
/// capture Arc-cloned dispatcher state at construction time
/// without sharing the plugin itself across the task boundary.
type AsyncProbe = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = SupervisorObservations> + Send,
            >,
        > + Send
        + Sync,
>;
type AsyncRecovery = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;
type AsyncRaise = Arc<
    dyn Fn()
            -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

/// Bundle of action callbacks the supervisor task invokes.
#[derive(Clone)]
pub struct SupervisorActions {
    /// Build one observations snapshot. Called every tick.
    pub probe: AsyncProbe,
    /// Raise the critical-recovery hotspot. Called once when
    /// `SupervisorDecision::RaiseCriticalRecovery` fires.
    /// `true` means the access point is up. `false` means
    /// this attempt did not raise it, and the latch must
    /// be released so a later offline window can try again.
    pub raise_critical_recovery: AsyncRaise,
    /// Tear the recovery hotspot down + re-apply the operator's
    /// intent. Called once when `SupervisorDecision::RestoreSta`
    /// fires.
    pub restore_sta: AsyncRecovery,
    /// Look at the host's Wi-Fi netdevs and re-apply the saved
    /// intent if one appeared or disappeared. Called after every
    /// probe cycle, boot included; the first call only records
    /// what the host has.
    pub wifi_hotplug: AsyncRecovery,
}

/// Handle on the running supervisor task. The plugin stores one
/// of these per loaded instance; `Plugin::unload` calls
/// `shutdown` and awaits the task.
pub struct SupervisorTask {
    /// Tokio task running the probe loop.
    pub task: JoinHandle<()>,
    /// Shutdown signal — `notify_one()` to stop the loop.
    pub shutdown: Arc<Notify>,
    /// Watch sender publishing the live view. Wire-op handlers
    /// borrow the receiver to render `network.nm.supervisor.status`
    /// without polling the task.
    pub view: watch::Sender<SupervisorView>,
}

impl SupervisorTask {
    /// Stop the supervisor gracefully. Idempotent.
    pub async fn shutdown(self) {
        self.shutdown.notify_one();
        let _ = self.task.await;
    }
}

/// Spawn the supervisor with today's default single-source
/// configuration: a polling event source at
/// `config.interval_ms`. Equivalent to
/// [`spawn_with_sources`] called with one
/// [`crate::source::polling::PollingEventSource`].
///
/// External behaviour matches today exactly: an initial
/// probe at startup, subsequent probes every
/// `interval_ms`, recovery callbacks fired on
/// state-machine decisions.
pub fn spawn(
    config: SupervisorConfig,
    actions: SupervisorActions,
    plugin_log_tag: &'static str,
) -> SupervisorTask {
    let polling =
        crate::source::polling::PollingEventSource::new(config.interval_ms);
    spawn_with_sources(config, actions, vec![Box::new(polling)], plugin_log_tag)
}

/// Spawn the supervisor consuming an arbitrary set of
/// [`crate::source::LinkEventSource`] implementations.
///
/// Each source runs in its own fan-in task and pushes
/// every emitted event into a shared `mpsc` queue. The
/// supervisor's main loop awaits on the queue, runs the
/// `compose_observations` callback after every wake, and
/// applies the existing `step` state machine. Wire-side
/// behaviour is identical whether one source or many drive
/// the wakes — events are timing, observations are data.
///
/// The supervisor fires an explicit initial probe at boot
/// before entering the source-consumption loop, so the
/// first wire-op-readable snapshot reflects the device's
/// current state without waiting on a source.
///
/// Sources are *consumed* by the supervisor; the caller
/// hands them in as `Vec<Box<dyn LinkEventSource>>`.
/// Empty source lists are refused — at least the polling
/// source must be present, or the supervisor never wakes.
pub fn spawn_with_sources(
    config: SupervisorConfig,
    actions: SupervisorActions,
    mut sources: Vec<Box<dyn crate::source::LinkEventSource>>,
    plugin_log_tag: &'static str,
) -> SupervisorTask {
    assert!(
        !sources.is_empty(),
        "supervisor: at least one LinkEventSource is required \
         (the polling source is the universal-floor implementation)"
    );

    let (view_tx, _view_rx_initial) = watch::channel(SupervisorView::default());
    let shutdown = Arc::new(Notify::new());
    // Separate notifier for source-task shutdown. The main
    // task fans wakes out to every parked source on exit;
    // `notify_one` on the main shutdown is consumed by the
    // main task only, and `notify_waiters` on the source
    // shutdown wakes every parked source at once. Splitting
    // the surfaces avoids the multi-waiter starvation that
    // a single shared `Notify` exhibits when more than one
    // task awaits it.
    let source_shutdown = Arc::new(Notify::new());
    let (event_tx, mut event_rx) =
        tokio::sync::mpsc::channel::<SourceEvent>(128);

    // One fan-in task per source. Each pumps its events
    // into the shared channel until the source returns
    // `None` (shutdown signalled or stream ended) or the
    // channel's receiver drops.
    for source in sources.drain(..) {
        let source_name = source.name();
        let s_shutdown = Arc::clone(&source_shutdown);
        let tx = event_tx.clone();
        tokio::spawn(async move {
            let mut source = source;
            while let Some(event) = source.next_event(&s_shutdown).await {
                if tx
                    .send(SourceEvent {
                        source: source_name,
                        event,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            tracing::debug!(
                plugin = plugin_log_tag,
                source = source_name,
                "supervisor: source stream ended"
            );
        });
    }
    drop(event_tx);

    let task_shutdown = Arc::clone(&shutdown);
    let task_source_shutdown = Arc::clone(&source_shutdown);
    let task_view = view_tx.clone();
    let actions_for_task = actions.clone();
    let task = tokio::spawn(async move {
        // Initial probe — guarantees the first wire-op
        // `network.nm.supervisor.status` read sees a
        // populated SupervisorView regardless of how slowly
        // the first source produces its first event.
        run_probe_cycle(
            &actions_for_task,
            &task_view,
            &config,
            plugin_log_tag,
            "boot",
        )
        .await;

        // Track when the last non-polling source emitted an
        // event. Used to filter the polling source's
        // `PeriodicTick` per the connectivity-check redesign: when an event source has
        // fired within `cold_start_window_ms`, the
        // `PeriodicTick` is redundant and is dropped. When the
        // window elapses without any non-polling event, the
        // polling source's tick is honoured as the supervisor's
        // fallback trigger.
        //
        // Initial value `now()` so that the first
        // `cold_start_window_ms` after boot suppresses polling
        // ticks (the boot probe already ran above; further
        // ticks should only fire after event sources have had a
        // chance to admit and emit).
        let mut last_non_polling_event_at = std::time::Instant::now();

        loop {
            tokio::select! {
                maybe_event = event_rx.recv() => {
                    let Some(SourceEvent { source, event }) = maybe_event
                    else {
                        // All fan-in tasks dropped their senders —
                        // sources are gone. Continue running on the
                        // shutdown channel only; existing wire-op
                        // readers still see the last published view.
                        tracing::warn!(
                            plugin = plugin_log_tag,
                            "supervisor: all sources ended; entering shutdown-only mode"
                        );
                        // Without sources we have nothing else to do
                        // until shutdown signals.
                        let _ = task_shutdown.notified().await;
                        break;
                    };
                    // Filter the polling source's `PeriodicTick`
                    // when event sources are healthy: drop if
                    // the most recent non-polling event was
                    // within `cold_start_window_ms`.
                    let is_polling_tick = source == "polling"
                        && matches!(
                            event,
                            crate::source::LinkEvent::PeriodicTick
                        );
                    if is_polling_tick {
                        let elapsed =
                            last_non_polling_event_at.elapsed().as_millis()
                                as u64;
                        if elapsed < config.cold_start_window_ms {
                            tracing::trace!(
                                plugin = plugin_log_tag,
                                source = source,
                                elapsed_ms = elapsed,
                                cold_start_window_ms =
                                    config.cold_start_window_ms,
                                "supervisor: polling tick filtered — \
                                 event source fired within cold-start \
                                 window"
                            );
                            continue;
                        }
                    } else {
                        // Any non-polling event resets the
                        // window.
                        last_non_polling_event_at =
                            std::time::Instant::now();
                    }
                    tracing::trace!(
                        plugin = plugin_log_tag,
                        source = source,
                        kind = event.kind(),
                        "supervisor: source event"
                    );
                    run_probe_cycle(
                        &actions_for_task,
                        &task_view,
                        &config,
                        plugin_log_tag,
                        source,
                    )
                    .await;
                }
                _ = task_shutdown.notified() => {
                    tracing::debug!(
                        plugin = plugin_log_tag,
                        "supervisor: shutdown signal received"
                    );
                    break;
                }
            }
        }
        // Fan the shutdown out to every parked source task
        // so the runtime doesn't orphan them.
        task_source_shutdown.notify_waiters();
    });

    SupervisorTask {
        task,
        shutdown,
        view: view_tx,
    }
}

/// One event fanned in from a per-source task.
#[derive(Debug, Clone)]
struct SourceEvent {
    source: &'static str,
    event: crate::source::LinkEvent,
}

/// Run one probe → step → publish cycle. Extracted so the
/// boot probe and the event-driven probe share one
/// pipeline, satisfying the ADR invariant that every wake
/// exits through the same compose-step-publish path.
async fn run_probe_cycle(
    actions: &SupervisorActions,
    view_tx: &watch::Sender<SupervisorView>,
    config: &SupervisorConfig,
    plugin_log_tag: &'static str,
    trigger: &'static str,
) {
    let obs = (actions.probe)().await;
    let prev = view_tx.borrow().clone();
    let (next, decision) = step(&prev, obs, config);
    let _ = view_tx.send(next.clone());
    match decision {
        SupervisorDecision::NoAction => {}
        SupervisorDecision::RaiseCriticalRecovery => {
            tracing::warn!(
                plugin = plugin_log_tag,
                trigger,
                reachability = ?next.reachability,
                state_ticks = next.state_ticks,
                "supervisor: raising critical-recovery hotspot"
            );
            let raised = (actions.raise_critical_recovery)().await;
            if !raised {
                let mut rolled = view_tx.borrow().clone();
                rolled.critical_recovery_active = false;
                let _ = view_tx.send(rolled);
                tracing::warn!(
                    plugin = plugin_log_tag,
                    trigger,
                    "supervisor: critical-recovery did not raise; \
                     the next offline window will try again"
                );
            }
        }
        SupervisorDecision::RestoreSta => {
            tracing::info!(
                plugin = plugin_log_tag,
                trigger,
                reachability = ?next.reachability,
                state_ticks = next.state_ticks,
                "supervisor: restoring STA after recovery"
            );
            (actions.restore_sta)().await;
        }
    }
    (actions.wifi_hotplug)().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn obs_online() -> SupervisorObservations {
        SupervisorObservations {
            nm_connectivity: Some("full".to_string()),
            probe_http_code: Some(204),
            probe_effective_url: None,
            ethernet_carrier_up: false,
            wifi_associated: true,
            nm_managed_uplink: true,
        }
    }

    fn obs_offline() -> SupervisorObservations {
        SupervisorObservations {
            nm_connectivity: Some("none".to_string()),
            probe_http_code: None,
            probe_effective_url: None,
            ethernet_carrier_up: false,
            wifi_associated: false,
            nm_managed_uplink: false,
        }
    }

    fn obs_portal() -> SupervisorObservations {
        SupervisorObservations {
            nm_connectivity: Some("portal".to_string()),
            probe_http_code: Some(302),
            probe_effective_url: Some("http://hotel.portal/login".to_string()),
            ethernet_carrier_up: false,
            wifi_associated: true,
            nm_managed_uplink: true,
        }
    }

    #[test]
    fn classify_online_when_nm_says_full() {
        assert_eq!(
            classify_reachability(&obs_online()),
            ReachabilityState::Online
        );
    }

    #[test]
    fn classify_offline_when_no_uplink() {
        assert_eq!(
            classify_reachability(&obs_offline()),
            ReachabilityState::Offline
        );
    }

    #[test]
    fn classify_portal_when_redirect_observed() {
        assert_eq!(
            classify_reachability(&obs_portal()),
            ReachabilityState::Portal
        );
    }

    #[test]
    fn classify_limited_when_no_204_no_redirect() {
        let obs = SupervisorObservations {
            nm_connectivity: None,
            probe_http_code: Some(500),
            probe_effective_url: None,
            ethernet_carrier_up: true,
            wifi_associated: false,
            nm_managed_uplink: false,
        };
        assert_eq!(classify_reachability(&obs), ReachabilityState::Limited);
    }

    #[test]
    fn classify_uses_curl_when_nm_unknown() {
        let obs = SupervisorObservations {
            nm_connectivity: Some("unknown".to_string()),
            probe_http_code: Some(204),
            probe_effective_url: None,
            ethernet_carrier_up: false,
            wifi_associated: true,
            nm_managed_uplink: true,
        };
        assert_eq!(classify_reachability(&obs), ReachabilityState::Online);
    }

    /// A host whose only working uplink is a wired interface
    /// NetworkManager was configured never to manage:
    ///
    /// ```text
    /// /sys/class/net/<eth>/carrier     1
    /// ip route show default            via <gateway> dev <eth>
    /// nmcli -t -f CONNECTIVITY general none
    /// nmcli device status              <eth>   ethernet  unmanaged
    ///                                  <wifi>  wifi      disconnected
    ///                                  lo      loopback  connected (externally)
    /// ```
    ///
    /// `[ifupdown] managed=false` in `NetworkManager.conf`, beside
    /// an `iface <eth> inet dhcp` stanza, leaves the cable to
    /// dhcpcd. NM manages no uplink and so answers `none` — while
    /// the host is routing over that very cable.
    fn obs_carrier_held_outside_nm() -> SupervisorObservations {
        SupervisorObservations {
            nm_connectivity: Some("none".to_string()),
            probe_http_code: None,
            probe_effective_url: None,
            ethernet_carrier_up: true,
            wifi_associated: false,
            nm_managed_uplink: false,
        }
    }

    /// A carrier NetworkManager cannot see is still a carrier.
    /// `none` from a manager holding no uplink must not sink a
    /// routing host to `Offline`.
    #[test]
    fn classify_does_not_score_offline_when_nm_cannot_see_the_carrier() {
        let got = classify_reachability(&obs_carrier_held_outside_nm());
        assert_ne!(
            got,
            ReachabilityState::Offline,
            "a cable NM does not manage was scored Offline on NM's word"
        );
        // Falls through to the probe. `ProbeKind::Off` leaves no
        // HTTP code, so the honest verdict is Limited: the host
        // routes, and internet reachability was never tested.
        assert_eq!(got, ReachabilityState::Limited);
        // The point of the row: Limited is serviceable, so the
        // supervisor does not trigger critical recovery and does
        // not take the station down to recover a working host.
        assert!(got.is_serviceable());
    }

    /// The counterweight. `none` from a manager that *is* holding
    /// a connected device remains a verdict, and still means
    /// Offline — otherwise this row would have deleted the arm
    /// rather than qualified it.
    #[test]
    fn classify_offline_when_nm_says_none_and_holds_the_uplink() {
        let obs = SupervisorObservations {
            nm_managed_uplink: true,
            ..obs_carrier_held_outside_nm()
        };
        assert_eq!(classify_reachability(&obs), ReachabilityState::Offline);
    }

    #[test]
    fn step_advances_ticks_on_steady_state() {
        let config = SupervisorConfig {
            interval_ms: 1000,
            ..SupervisorConfig::default()
        };
        let prev = SupervisorView {
            reachability: ReachabilityState::Online,
            state_ticks: 5,
            ..Default::default()
        };
        let (view, dec) = step(&prev, obs_online(), &config);
        assert_eq!(view.reachability, ReachabilityState::Online);
        assert_eq!(view.state_ticks, 6);
        assert_eq!(dec, SupervisorDecision::NoAction);
    }

    #[test]
    fn step_raises_critical_recovery_after_offline_grace() {
        let config = SupervisorConfig {
            interval_ms: 1000,
            critical_grace_ms: 3000,
            ..SupervisorConfig::default()
        };
        // Build a starting view that already saw two offline
        // ticks (so the third tick crosses the 3s grace).
        // `ever_serviceable = true` so this is a post-run-time
        // no-carrier state, not a boot-transient — the standard
        // `critical_grace_ms` applies.
        let prev = SupervisorView {
            reachability: ReachabilityState::Offline,
            state_ticks: 2,
            critical_recovery_active: false,
            ever_serviceable: true,
            ..Default::default()
        };
        let (view, dec) = step(&prev, obs_offline(), &config);
        assert_eq!(view.reachability, ReachabilityState::Offline);
        assert_eq!(view.state_ticks, 3);
        assert!(view.critical_recovery_active);
        assert_eq!(dec, SupervisorDecision::RaiseCriticalRecovery);
    }

    #[tokio::test]
    async fn missed_raise_does_not_stick() {
        let config = SupervisorConfig {
            interval_ms: 1000,
            critical_grace_ms: 3000,
            ..SupervisorConfig::default()
        };
        let (tx, _rx) = watch::channel(SupervisorView {
            reachability: ReachabilityState::Offline,
            state_ticks: 2,
            critical_recovery_active: false,
            ever_serviceable: true,
            ..SupervisorView::default()
        });
        let raises = Arc::new(AtomicUsize::new(0));
        let probe = Arc::new(|| {
            Box::pin(async { obs_offline() })
                as std::pin::Pin<
                    Box<
                        dyn std::future::Future<Output = SupervisorObservations>
                            + Send,
                    >,
                >
        });
        let raises_for_cb = Arc::clone(&raises);
        let raise = Arc::new(move || {
            let raises_for_cb = Arc::clone(&raises_for_cb);
            Box::pin(async move {
                raises_for_cb.fetch_add(1, Ordering::Relaxed);
                false
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = bool> + Send>,
                >
        });
        let restore: AsyncRecovery = Arc::new(|| {
            Box::pin(async {})
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = ()> + Send>,
                >
        });
        let actions = SupervisorActions {
            probe,
            raise_critical_recovery: raise,
            restore_sta: Arc::clone(&restore),
            wifi_hotplug: restore,
        };
        run_probe_cycle(&actions, &tx, &config, "test", "test").await;
        assert_eq!(raises.load(Ordering::Relaxed), 1);
        assert!(
            !tx.borrow().critical_recovery_active,
            "a raise that did not bring the access point up must not stick"
        );
        run_probe_cycle(&actions, &tx, &config, "test", "test").await;
        assert_eq!(
            raises.load(Ordering::Relaxed),
            2,
            "the next offline window must try again"
        );
    }

    /// REQUIRED PIN: one raise per grace window.
    ///
    /// A raise that succeeded latches, and the latch is what
    /// stops the supervisor spending a fresh activation on every
    /// tick while the device is still offline. On a single-radio
    /// chip each of those is the beacon stopping and restarting,
    /// so a re-raise inside the same window is not a retry — it
    /// is the access point going away again under whoever just
    /// connected to it.
    ///
    /// The companion above covers the other direction: a raise
    /// that did NOT come up releases the latch, so the next
    /// window tries again.
    #[tokio::test]
    async fn a_successful_raise_does_not_fire_again_in_the_same_window() {
        let config = SupervisorConfig {
            interval_ms: 1000,
            critical_grace_ms: 3000,
            ..SupervisorConfig::default()
        };
        let (tx, _rx) = watch::channel(SupervisorView {
            reachability: ReachabilityState::Offline,
            state_ticks: 2,
            critical_recovery_active: false,
            ever_serviceable: true,
            ..SupervisorView::default()
        });
        let raises = Arc::new(AtomicUsize::new(0));
        let probe = Arc::new(|| {
            Box::pin(async { obs_offline() })
                as std::pin::Pin<
                    Box<
                        dyn std::future::Future<Output = SupervisorObservations>
                            + Send,
                    >,
                >
        });
        let raises_for_cb = Arc::clone(&raises);
        let raise = Arc::new(move || {
            let raises_for_cb = Arc::clone(&raises_for_cb);
            Box::pin(async move {
                raises_for_cb.fetch_add(1, Ordering::Relaxed);
                // This one came up.
                true
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = bool> + Send>,
                >
        });
        let restore: AsyncRecovery = Arc::new(|| {
            Box::pin(async {})
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = ()> + Send>,
                >
        });
        let actions = SupervisorActions {
            probe,
            raise_critical_recovery: raise,
            restore_sta: Arc::clone(&restore),
            wifi_hotplug: restore,
        };

        run_probe_cycle(&actions, &tx, &config, "test", "test").await;
        assert_eq!(raises.load(Ordering::Relaxed), 1);
        assert!(
            tx.borrow().critical_recovery_active,
            "a raise that came up latches for this window"
        );

        // Still offline, still the same window.
        run_probe_cycle(&actions, &tx, &config, "test", "test").await;
        run_probe_cycle(&actions, &tx, &config, "test", "test").await;
        assert_eq!(
            raises.load(Ordering::Relaxed),
            1,
            "the access point is up; re-raising it inside the same \
             window stops the beacon under a connected operator"
        );
    }

    #[test]
    fn step_suppresses_critical_recovery_during_boot_transient() {
        // Boot-transient no-carrier: `ever_serviceable` is false
        // and Offline persists past `critical_grace_ms` but has
        // NOT reached `boot_transient_grace_ms`. The state machine
        // must NOT raise critical-recovery on this cadence — an
        // interface that has never come up yet cannot be said to
        // have "gone down".
        let config = SupervisorConfig {
            interval_ms: 1000,
            critical_grace_ms: 3000,
            boot_transient_grace_ms: 300_000,
            ..SupervisorConfig::default()
        };
        let prev = SupervisorView {
            reachability: ReachabilityState::Offline,
            state_ticks: 2,
            critical_recovery_active: false,
            ever_serviceable: false,
            ..Default::default()
        };
        let (view, dec) = step(&prev, obs_offline(), &config);
        assert_eq!(view.reachability, ReachabilityState::Offline);
        assert_eq!(view.state_ticks, 3);
        assert!(!view.critical_recovery_active);
        assert_eq!(dec, SupervisorDecision::NoAction);
    }

    #[test]
    fn step_raises_critical_recovery_after_boot_transient_grace_when_never_serviceable(
    ) {
        // Boot-transient no-carrier that has persisted past even
        // the longer `boot_transient_grace_ms` window. A genuinely
        // stuck device eventually gets its recovery hotspot raised.
        let config = SupervisorConfig {
            interval_ms: 1000,
            critical_grace_ms: 3000,
            boot_transient_grace_ms: 3000,
            ..SupervisorConfig::default()
        };
        let prev = SupervisorView {
            reachability: ReachabilityState::Offline,
            state_ticks: 2,
            critical_recovery_active: false,
            ever_serviceable: false,
            ..Default::default()
        };
        let (view, dec) = step(&prev, obs_offline(), &config);
        assert_eq!(view.state_ticks, 3);
        assert!(view.critical_recovery_active);
        assert_eq!(dec, SupervisorDecision::RaiseCriticalRecovery);
    }

    #[test]
    fn step_marks_ever_serviceable_on_first_serviceable_transition() {
        // The first serviceable observation flips `ever_serviceable`
        // to true and persists across subsequent transitions.
        let config = SupervisorConfig::default();
        let prev = SupervisorView {
            reachability: ReachabilityState::Offline,
            ever_serviceable: false,
            ..Default::default()
        };
        let (view, _) = step(&prev, obs_online(), &config);
        assert!(view.ever_serviceable);

        let (view2, _) = step(&view, obs_offline(), &config);
        assert!(view2.ever_serviceable);
    }

    #[test]
    fn step_restores_sta_after_serviceable_grace() {
        let config = SupervisorConfig {
            interval_ms: 1000,
            restore_grace_ms: 3000,
            ..SupervisorConfig::default()
        };
        let prev = SupervisorView {
            reachability: ReachabilityState::Online,
            state_ticks: 2,
            critical_recovery_active: true,
            ..Default::default()
        };
        let (view, dec) = step(&prev, obs_online(), &config);
        assert_eq!(view.state_ticks, 3);
        assert!(!view.critical_recovery_active);
        assert_eq!(dec, SupervisorDecision::RestoreSta);
    }

    #[test]
    fn step_records_portal_url_when_classified_as_portal() {
        let config = SupervisorConfig::default();
        let prev = SupervisorView::default();
        let (view, _) = step(&prev, obs_portal(), &config);
        assert_eq!(view.reachability, ReachabilityState::Portal);
        let portal = view.portal.expect("portal info recorded");
        assert_eq!(portal.portal_url, "http://hotel.portal/login");
    }

    #[test]
    fn step_clears_portal_when_state_leaves_portal() {
        let config = SupervisorConfig::default();
        let prev = SupervisorView {
            reachability: ReachabilityState::Portal,
            portal: Some(PortalInfo {
                portal_url: "http://old/login".into(),
                since: Some(Instant::now()),
            }),
            ..Default::default()
        };
        let (view, _) = step(&prev, obs_online(), &config);
        assert_eq!(view.reachability, ReachabilityState::Online);
        assert!(view.portal.is_none());
    }

    // -----------------------------------------------------
    // spawn_with_sources integration tests — verify the
    // multi-source consumer composes the trait + state
    // machine pipeline correctly.
    // -----------------------------------------------------

    use crate::source::{LinkEvent, LinkEventSource, LinkSourceCapabilities};

    /// In-memory test source that fires `count` events then
    /// stops responding (returns `None` on subsequent
    /// next_event calls). Drives deterministic supervisor
    /// tests without sleeping.
    struct ScriptedSource {
        name: &'static str,
        events: std::sync::Mutex<std::collections::VecDeque<LinkEvent>>,
        capabilities: LinkSourceCapabilities,
    }

    impl ScriptedSource {
        fn new(name: &'static str, events: Vec<LinkEvent>) -> Self {
            Self {
                name,
                events: std::sync::Mutex::new(events.into_iter().collect()),
                capabilities: LinkSourceCapabilities::polling(),
            }
        }
    }

    #[async_trait::async_trait]
    impl LinkEventSource for ScriptedSource {
        fn name(&self) -> &'static str {
            self.name
        }
        fn capabilities(&self) -> LinkSourceCapabilities {
            self.capabilities
        }
        async fn next_event(&mut self, shutdown: &Notify) -> Option<LinkEvent> {
            // Pop one event; on empty, wait for shutdown.
            let event = self.events.lock().unwrap().pop_front();
            match event {
                Some(e) => Some(e),
                None => {
                    shutdown.notified().await;
                    None
                }
            }
        }
    }

    fn echo_actions(probe_count: Arc<AtomicUsize>) -> SupervisorActions {
        let probe = Arc::new(move || {
            let probe_count = Arc::clone(&probe_count);
            Box::pin(async move {
                probe_count.fetch_add(1, Ordering::Relaxed);
                obs_online()
            })
                as std::pin::Pin<
                    Box<
                        dyn std::future::Future<Output = SupervisorObservations>
                            + Send,
                    >,
                >
        });
        let noop: AsyncRecovery = Arc::new(|| {
            Box::pin(async {})
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = ()> + Send>,
                >
        });
        let raise_noop = Arc::new(|| {
            Box::pin(async { false })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = bool> + Send>,
                >
        });
        SupervisorActions {
            probe,
            raise_critical_recovery: raise_noop,
            restore_sta: Arc::clone(&noop),
            wifi_hotplug: noop,
        }
    }

    #[tokio::test]
    async fn every_probe_cycle_looks_at_the_wifi_netdevs_once() {
        // The boot cycle and every event-driven cycle end with one
        // look at the host's Wi-Fi netdevs. Whether the look
        // changes anything is the plugin's to say; the supervisor
        // only makes sure it happens, once per wake.
        let looks = Arc::new(AtomicUsize::new(0));
        let mut actions = echo_actions(Arc::new(AtomicUsize::new(0)));
        let looks_for_cb = Arc::clone(&looks);
        actions.wifi_hotplug = Arc::new(move || {
            let looks = Arc::clone(&looks_for_cb);
            Box::pin(async move {
                looks.fetch_add(1, Ordering::Relaxed);
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = ()> + Send>,
                >
        });
        let (tx, _rx) = watch::channel(SupervisorView::default());
        let config = SupervisorConfig::default();
        run_probe_cycle(&actions, &tx, &config, "test", "boot").await;
        assert_eq!(looks.load(Ordering::Relaxed), 1);
        run_probe_cycle(&actions, &tx, &config, "test", "rtnetlink").await;
        run_probe_cycle(&actions, &tx, &config, "test", "rtnetlink").await;
        assert_eq!(looks.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn spawn_with_sources_fires_boot_probe_before_any_event() {
        let probe_count = Arc::new(AtomicUsize::new(0));
        let actions = echo_actions(Arc::clone(&probe_count));
        // Source that never produces an event — its events
        // queue is empty, so it parks on shutdown.
        let source = Box::new(ScriptedSource::new("scripted-empty", vec![]));
        let task = spawn_with_sources(
            SupervisorConfig::default(),
            actions,
            vec![source],
            "test",
        );
        // Yield enough for the boot probe to run.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            probe_count.load(Ordering::Relaxed) >= 1,
            "boot probe must fire exactly once before any source event"
        );
        task.shutdown().await;
    }

    #[tokio::test]
    async fn spawn_with_sources_runs_probe_per_event() {
        let probe_count = Arc::new(AtomicUsize::new(0));
        let actions = echo_actions(Arc::clone(&probe_count));
        let source = Box::new(ScriptedSource::new(
            "scripted-three",
            vec![
                LinkEvent::InterfaceStateChanged {
                    interface: Some("wlan0".into()),
                },
                LinkEvent::ConnectivityChanged,
                LinkEvent::WifiAssociationChanged { associated: true },
            ],
        ));
        let task = spawn_with_sources(
            SupervisorConfig::default(),
            actions,
            vec![source],
            "test",
        );
        // Let the boot probe + 3 event-driven probes run.
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        // 1 boot + 3 events = 4 probes minimum.
        assert!(
            probe_count.load(Ordering::Relaxed) >= 4,
            "expected ≥4 probes (boot + 3 events); got {}",
            probe_count.load(Ordering::Relaxed)
        );
        task.shutdown().await;
    }

    #[tokio::test]
    async fn spawn_with_sources_multi_source_fans_in_independently() {
        let probe_count = Arc::new(AtomicUsize::new(0));
        let actions = echo_actions(Arc::clone(&probe_count));
        let source_a = Box::new(ScriptedSource::new(
            "source-a",
            vec![LinkEvent::ConnectivityChanged; 3],
        ));
        let source_b = Box::new(ScriptedSource::new(
            "source-b",
            vec![LinkEvent::InterfaceStateChanged { interface: None }; 2],
        ));
        let task = spawn_with_sources(
            SupervisorConfig::default(),
            actions,
            vec![source_a, source_b],
            "test",
        );
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        // 1 boot + 5 events = 6 probes minimum.
        assert!(
            probe_count.load(Ordering::Relaxed) >= 6,
            "expected ≥6 probes (boot + 3 from a + 2 from b); got {}",
            probe_count.load(Ordering::Relaxed)
        );
        task.shutdown().await;
    }

    #[tokio::test]
    #[should_panic(expected = "at least one LinkEventSource is required")]
    async fn spawn_with_sources_refuses_empty_source_list() {
        let probe_count = Arc::new(AtomicUsize::new(0));
        let actions = echo_actions(probe_count);
        let _ = spawn_with_sources(
            SupervisorConfig::default(),
            actions,
            vec![],
            "test",
        );
    }
}
