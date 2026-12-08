// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The receiver's lifecycle.
//!
//! Disabled is the default and means nothing is registered with the host
//! stack and the adapter is neither discoverable nor pairable. Enabling
//! connects to the stack, powers the radio if it was off, makes sure no
//! pairing window is left open, then registers the sink endpoint and the
//! pairing agent. A stack that is absent, an adapter that is missing or
//! blocked, or a registration that is refused leaves the receiver enabled but
//! `degraded` with a reason code, and it tries again.
//!
//! Visibility is closed by default. Enabling alone lets already-paired
//! devices connect and nothing more: a stranger cannot find the device. Only
//! an explicit, bounded **pairing window** makes the adapter discoverable and
//! pairable, and it closes on timeout, on the first pairing, on request and on
//! disable.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime};

use evo_plugin_sdk::contract::{
    ExternalAddressing, SubjectAnnouncement, SubjectAnnouncer,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::{
    unbounded_channel, UnboundedReceiver, UnboundedSender,
};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::bluez::{
    device_of_transport, AdapterInfo, Bluez, BtError, Connector, DeviceInfo,
    Event, ItemKind, Listing, PlayStatus, PlayerCommand, PlayerInfo,
    RemoteInfo, TransportState, VOLUME_MAX,
};
use crate::player::Tags;
use crate::policy::{is_address, PairingGate};
use crate::state::{self, Persisted};
use crate::stream::{Audio, End, Note, ProgressSample, Stream};

/// Subject type of the receiver's state.
pub const SUBJECT_TYPE: &str = "audio_receiver_bluetooth";
/// Addressing scheme of the singleton.
pub const SUBJECT_SCHEME: &str = "evo.audio.receiver.bluetooth";
/// Addressing value of the singleton.
pub const SUBJECT_VALUE: &str = "local";

/// The verbs this plugin answers.
pub const VERBS: [&str; 12] = [
    "receiver.bluetooth.get_state",
    "receiver.bluetooth.enable",
    "receiver.bluetooth.disable",
    "receiver.bluetooth.start_pairing",
    "receiver.bluetooth.stop_pairing",
    "receiver.bluetooth.forget_device",
    "receiver.bluetooth.control",
    "receiver.bluetooth.set_volume",
    "receiver.bluetooth.seek",
    "receiver.bluetooth.list_items",
    "receiver.bluetooth.open_folder",
    "receiver.bluetooth.play_item",
];

/// The pairing window when the caller names none, in seconds.
pub const WINDOW_DEFAULT: u32 = 120;
/// The longest pairing window, in seconds.
pub const WINDOW_MAX: u32 = 300;

/// Seconds added to the window for the host stack's own timeouts. They are
/// the backstop for a plugin that dies mid-window, so the plugin's own close
/// must always come first: when the stack's timer closes the adapter instead,
/// the stack reports it closed but the controller can stay visible over the
/// air.
pub const STACK_MARGIN: u32 = 5;

/// Degraded reasons.
pub mod reason {
    /// The stack is not running or cannot be reached.
    pub const UNAVAILABLE: &str = "bluetooth_unavailable";
    /// There is no adapter.
    pub const NO_ADAPTER: &str = "no_adapter";
    /// The radio is blocked and will not power on.
    pub const BLOCKED: &str = "adapter_blocked";
    /// The stack refused the endpoint or the agent.
    pub const ENDPOINT_REFUSED: &str = "endpoint_refused";
}

/// Whether `verb` is one of ours.
pub fn is_verb(verb: &str) -> bool {
    VERBS.contains(&verb)
}

/// The singleton's addressing.
pub fn addressing() -> ExternalAddressing {
    ExternalAddressing {
        scheme: SUBJECT_SCHEME.to_string(),
        value: SUBJECT_VALUE.to_string(),
    }
}

/// Knobs that differ between production and a test.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// How long to wait before trying again after a failure.
    pub retry_every: Duration,
    /// How often a running stream checks that the capture is still the
    /// player's.
    pub watch_every: Duration,
    /// How often a source that wants to stream and was refused is asked
    /// about again.
    pub stream_retry_every: Duration,
    /// How long after an operator's stop a source's asking to start is taken
    /// as the source asking again (and so held back) and not as a new play.
    pub park_grace: Duration,
}

impl RuntimeConfig {
    /// Production settings.
    pub fn production() -> Self {
        Self {
            retry_every: Duration::from_secs(15),
            watch_every: Duration::from_secs(2),
            stream_retry_every: Duration::from_secs(3),
            park_grace: Duration::from_secs(5),
        }
    }
}

/// Where the receiver stands, before the window and the devices are looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Base {
    Disabled,
    Starting,
    Running,
    Degraded(String),
}

/// The radio, as shown to the operator.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AdapterBrief {
    /// Whether there is an adapter.
    pub present: bool,
    /// Whether the radio is on.
    pub powered: bool,
    /// The adapter's address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// An open pairing window, as shown to the operator.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PairingInfo {
    /// When it closes, in milliseconds since the epoch.
    pub until_ms: u64,
}

/// The envelope the verbs return and the subject carries. It never holds a
/// link key; the host stack keeps those.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Envelope {
    /// Wire version.
    pub v: u32,
    /// `disabled` | `starting` | `ready` | `pairing` | `connected` | `degraded`.
    pub state: &'static str,
    /// Reason code when `degraded`, else absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The operator switch.
    pub enabled: bool,
    /// The name a phone shows.
    pub friendly_name: String,
    /// The radio.
    pub adapter: AdapterBrief,
    /// The pairing window, while it is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PairingInfo>,
    /// The stream being played, while there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streaming: Option<StreamingInfo>,
    /// Why a source that wants to stream is not being played: one of
    /// `capture_busy` (another capture is playing), `playback_refused`,
    /// `loopback_unavailable`, `transport_refused`, `unsupported_rate`.
    /// Absent when nothing is being refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    /// The devices the stack knows (empty while disabled or degraded).
    pub devices: Vec<DeviceInfo>,
    /// What a connected phone says of its own player and volume, while it
    /// says anything. Absent when no connected phone has either.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteBrief>,
    /// Milliseconds since the Unix epoch at the last change.
    pub last_update_at_ms: u64,
}

/// A connected phone's own controls, as far as the stack reports them
/// (AVRCP). Nothing here is the sink's; it is what the phone said.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RemoteBrief {
    /// The phone.
    pub device: DeviceBrief,
    /// The volume the phone set, 0 to 100, while it has set one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_percent: Option<u8>,
    /// The phone's player: what it is doing and what it says it is playing.
    /// Absent when the phone has no player the stack can reach; `control`
    /// then has nobody to send to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player: Option<PlayerInfo>,
}

/// A percentage of the player's volume on the stack's scale of 0 to 127,
/// rounded to the nearest step.
pub fn raw_of(percent: u8) -> u16 {
    let percent = u32::from(percent.min(100));
    let max = u32::from(VOLUME_MAX);
    ((percent * max + 50) / 100) as u16
}

/// The volume on the stack's scale of 0 to 127 as a percentage of the
/// player's, rounded to the nearest whole number.
pub fn percent_of(raw: u16) -> u8 {
    let raw = u32::from(raw.min(VOLUME_MAX));
    let max = u32::from(VOLUME_MAX);
    ((raw * 100 + max / 2) / max) as u8
}

/// The stream being played, as shown to the operator.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StreamingInfo {
    /// The device that is playing.
    pub device: DeviceBrief,
    /// When the stream began, in milliseconds since the epoch.
    pub since_ms: u64,
}

/// A device, as shown beside a stream.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DeviceBrief {
    /// The device's address.
    pub address: String,
    /// The name it gave.
    pub name: String,
}

/// A source the operator stopped from the glass while it was still sending.
/// Its stream is not taken again until the source has stopped asking itself
/// (its transport has asked to start and given up), or has gone: otherwise
/// the operator's stop would last as long as it takes the source to ask
/// again, which is a moment.
struct Parked {
    /// The source device.
    address: String,
    /// Whether the source has asked to start since the stop.
    asked: bool,
    /// When the operator stopped it.
    since: tokio::time::Instant,
}

/// A stream in progress.
struct Running {
    stream: Stream,
    device: DeviceBrief,
    since_ms: u64,
}

struct Window {
    until_ms: u64,
    /// The stack's own timeouts before the window, put back when it closes.
    prev: (u32, u32),
    timer: JoinHandle<()>,
    epoch: u64,
}

struct Inner {
    persisted: Persisted,
    base: Base,
    bluez: Option<Arc<dyn Bluez>>,
    adapter: Option<AdapterInfo>,
    devices: Vec<DeviceInfo>,
    window: Option<Window>,
    /// The radio was off and this plugin switched it on.
    powered_by_us: bool,
    retry: Option<JoinHandle<()>>,
    events: Option<JoinHandle<()>>,
    /// Bumped every start and stop, so a late event is ignored.
    epoch: u64,
    /// Bumped every time a window opens, so a late timer is ignored.
    window_seq: u64,
    /// The stream being played.
    stream: Option<Running>,
    /// The transport of a source that wants to stream and is being refused.
    waiting: Option<String>,
    /// Why it is refused.
    blocked: Option<String>,
    /// Numbers the streams, so a late note for an earlier one is ignored.
    stream_seq: u64,
    /// Tries a refused source again.
    stream_retry: Option<JoinHandle<()>>,
    /// The source the operator stopped, while it has not stopped asking.
    parked: Option<Parked>,
    /// What the phone says of its player and volume.
    remote: Option<Remote>,
    /// The volume (the stack's scale) the phone had when it was last looked
    /// at while its stream was being played. A change from it moves the
    /// player's volume; the value a stream starts with does not.
    volume_seen: Option<u16>,
    /// The entries of the phone's library that listings have handed out, by
    /// handle: only these are opened or played. Dropped with the phone.
    library: std::collections::HashMap<String, (ItemKind, bool)>,
    /// The seek in progress: the phone's player is being held on a key until
    /// it reports the position that was asked for.
    seek: Option<SeekHold>,
    /// Numbers the seeks, so a chase that has been taken over stops.
    seek_seq: u64,
}

/// A fast forward or a rewind the phone's player is being held on.
struct SeekHold {
    /// Which seek holds it.
    seq: u64,
    /// The phone.
    address: String,
}

/// Which way a seek goes, and so which key it holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Way {
    Forward,
    Back,
}

impl Way {
    fn key(self) -> PlayerCommand {
        match self {
            Way::Forward => PlayerCommand::FastForward,
            Way::Back => PlayerCommand::Rewind,
        }
    }

    /// Whether the phone is at the target or past it, the way this seek
    /// goes.
    fn reached(self, position_ms: u32, target_ms: u32) -> bool {
        match self {
            Way::Forward => position_ms >= target_ms,
            Way::Back => position_ms <= target_ms,
        }
    }
}

/// How often a seek asks the phone where it is.
const SEEK_POLL: Duration = Duration::from_millis(250);
/// How long a held key may leave the position where it was before it is
/// pressed again: a phone that steps once for each press does not move the
/// position while the key is down.
const SEEK_STALL: Duration = Duration::from_secs(1);
/// The longest a seek holds the phone's player. The key is let go then
/// whether or not the position was reached.
const SEEK_LIMIT: Duration = Duration::from_secs(60);

/// A connected phone and what the stack knows of its controls.
struct Remote {
    device: DeviceBrief,
    info: RemoteInfo,
}

/// The runtime behind the verbs.
pub struct BluetoothRuntime {
    state_dir: PathBuf,
    cfg: RuntimeConfig,
    connector: Arc<dyn Connector>,
    gate: Arc<PairingGate>,
    audio: Audio,
    notes_tx: UnboundedSender<Note>,
    notes_rx: StdMutex<Option<UnboundedReceiver<Note>>>,
    inner: Mutex<Inner>,
    publisher: StdMutex<Option<Arc<dyn SubjectAnnouncer>>>,
}

/// A verb failed.
#[derive(Debug, thiserror::Error)]
pub enum VerbError {
    /// The verb is not one of ours.
    #[error("unknown request type {0:?}")]
    Unknown(String),
    /// The payload or the state was refused. The text never contains the
    /// payload.
    #[error("{0}")]
    Invalid(String),
    /// A persisted value could not be written.
    #[error("{0}")]
    State(#[from] state::StateError),
    /// The phone or the stack would not take a command. It may take it later.
    #[error("{0}")]
    Remote(String),
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The host name, shown when the stack has no adapter name to give.
pub fn host_friendly_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "evo".to_string())
}

fn reason_of(e: &BtError) -> &'static str {
    match e {
        BtError::NoAdapter => reason::NO_ADAPTER,
        BtError::Blocked => reason::BLOCKED,
        BtError::Refused(_) => reason::ENDPOINT_REFUSED,
        BtError::Unavailable(_) | BtError::NotFound => reason::UNAVAILABLE,
    }
}

#[derive(Deserialize, Default)]
struct PairingPayload {
    #[serde(default)]
    v: Option<u32>,
    #[serde(default)]
    seconds: Option<u32>,
}

#[derive(Deserialize)]
struct ForgetPayload {
    #[serde(default)]
    v: Option<u32>,
    address: String,
}

#[derive(Deserialize)]
struct ControlPayload {
    #[serde(default)]
    v: Option<u32>,
    action: String,
}

#[derive(Deserialize)]
struct VolumePayload {
    #[serde(default)]
    v: Option<u32>,
    percent: u64,
}

#[derive(Deserialize)]
struct SeekPayload {
    #[serde(default)]
    v: Option<u32>,
    position_ms: i64,
}

#[derive(Deserialize)]
struct PathPayload {
    #[serde(default)]
    v: Option<u32>,
    path: String,
}

fn check_version(v: Option<u32>) -> Result<(), VerbError> {
    if v.is_some_and(|v| v != 1) {
        return Err(VerbError::Invalid("unsupported payload version".into()));
    }
    Ok(())
}

/// Read the optional window length out of a `start_pairing` payload. Nothing
/// the payload says is repeated in an error.
fn parse_pairing(payload: &[u8]) -> Result<u32, VerbError> {
    let parsed: PairingPayload = if payload.iter().all(u8::is_ascii_whitespace)
    {
        PairingPayload::default()
    } else {
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid(
                "the payload is not a valid start_pairing request".into(),
            )
        })?
    };
    check_version(parsed.v)?;
    let seconds = parsed.seconds.unwrap_or(WINDOW_DEFAULT);
    if !(1..=WINDOW_MAX).contains(&seconds) {
        return Err(VerbError::Invalid(format!(
            "the pairing window must be 1 to {WINDOW_MAX} seconds"
        )));
    }
    Ok(seconds)
}

/// Read the command out of a `control` payload. Nothing the payload says is
/// repeated in an error.
fn parse_control(payload: &[u8]) -> Result<PlayerCommand, VerbError> {
    let parsed: ControlPayload =
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid(
                "the payload is not a valid control request".into(),
            )
        })?;
    check_version(parsed.v)?;
    PlayerCommand::parse(&parsed.action).ok_or_else(|| {
        VerbError::Invalid(
            "the action must be one of play, pause, stop, next, previous"
                .into(),
        )
    })
}

fn parse_volume(payload: &[u8]) -> Result<u8, VerbError> {
    let parsed: VolumePayload =
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid(
                "the payload is not a valid set_volume request".into(),
            )
        })?;
    check_version(parsed.v)?;
    u8::try_from(parsed.percent)
        .ok()
        .filter(|p| *p <= 100)
        .ok_or_else(|| VerbError::Invalid("the volume must be 0 to 100".into()))
}

fn parse_seek(payload: &[u8]) -> Result<u32, VerbError> {
    let parsed: SeekPayload =
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid("the payload is not a valid seek request".into())
        })?;
    check_version(parsed.v)?;
    u32::try_from(parsed.position_ms).map_err(|_| {
        VerbError::Invalid("the position must be 0 or more milliseconds".into())
    })
}

fn parse_path(payload: &[u8], verb: &str) -> Result<String, VerbError> {
    let parsed: PathPayload =
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid(format!(
                "the payload is not a valid {verb} request"
            ))
        })?;
    check_version(parsed.v)?;
    Ok(parsed.path)
}

fn parse_forget(payload: &[u8]) -> Result<String, VerbError> {
    let parsed: ForgetPayload =
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid(
                "the payload is not a valid forget_device request".into(),
            )
        })?;
    check_version(parsed.v)?;
    if !is_address(&parsed.address) {
        return Err(VerbError::Invalid(
            "the address is not a Bluetooth address".into(),
        ));
    }
    Ok(parsed.address.to_ascii_uppercase())
}

impl BluetoothRuntime {
    /// Open the runtime. Nothing is registered; call
    /// [`BluetoothRuntime::reconcile_on_load`] to honour a persisted switch.
    pub fn open(
        state_dir: &Path,
        cfg: RuntimeConfig,
        connector: Arc<dyn Connector>,
        audio: Audio,
    ) -> Self {
        let (notes_tx, notes_rx) = unbounded_channel();
        Self {
            state_dir: state_dir.to_path_buf(),
            cfg,
            connector,
            gate: Arc::new(PairingGate::new()),
            audio,
            notes_tx,
            notes_rx: StdMutex::new(Some(notes_rx)),
            inner: Mutex::new(Inner {
                persisted: state::load(state_dir),
                base: Base::Disabled,
                bluez: None,
                adapter: None,
                devices: Vec::new(),
                window: None,
                powered_by_us: false,
                retry: None,
                events: None,
                epoch: 0,
                window_seq: 0,
                stream: None,
                waiting: None,
                blocked: None,
                stream_seq: 0,
                stream_retry: None,
                parked: None,
                remote: None,
                volume_seen: None,
                library: std::collections::HashMap::new(),
                seek: None,
                seek_seq: 0,
            }),
            publisher: StdMutex::new(None),
        }
    }

    fn envelope_of(&self, g: &Inner) -> Envelope {
        let running = g.base == Base::Running;
        let word = match &g.base {
            Base::Disabled => "disabled",
            Base::Starting => "starting",
            Base::Degraded(_) => "degraded",
            Base::Running if g.window.is_some() => "pairing",
            Base::Running if g.stream.is_some() => "streaming",
            Base::Running if g.devices.iter().any(|d| d.connected) => {
                "connected"
            }
            Base::Running => "ready",
        };
        Envelope {
            v: 1,
            state: word,
            reason: match &g.base {
                Base::Degraded(r) => Some(r.clone()),
                _ => None,
            },
            enabled: g.persisted.enabled,
            friendly_name: g
                .adapter
                .as_ref()
                .map(|a| a.alias.clone())
                .filter(|a| !a.is_empty())
                .unwrap_or_else(host_friendly_name),
            adapter: AdapterBrief {
                present: g.adapter.is_some(),
                powered: g.adapter.as_ref().is_some_and(|a| a.powered),
                address: g.adapter.as_ref().map(|a| a.address.clone()),
            },
            pairing: g.window.as_ref().map(|w| PairingInfo {
                until_ms: w.until_ms,
            }),
            streaming: g.stream.as_ref().map(|r| StreamingInfo {
                device: r.device.clone(),
                since_ms: r.since_ms,
            }),
            blocked: if running { g.blocked.clone() } else { None },
            devices: if running {
                g.devices.clone()
            } else {
                Vec::new()
            },
            remote: g.remote.as_ref().filter(|_| running).map(|r| {
                RemoteBrief {
                    device: r.device.clone(),
                    volume_percent: r.info.volume.map(percent_of),
                    player: r.info.player.clone(),
                }
            }),
            last_update_at_ms: now_ms(),
        }
    }

    /// The current envelope.
    pub async fn get_state(&self) -> Envelope {
        let g = self.inner.lock().await;
        self.envelope_of(&g)
    }

    /// Attach the subject announcer and publish the current state.
    pub async fn attach_subject_publisher(
        &self,
        announcer: Arc<dyn SubjectAnnouncer>,
    ) -> Result<(), evo_plugin_sdk::contract::ReportError> {
        let env = self.get_state().await;
        announcer
            .announce(SubjectAnnouncement {
                subject_type: SUBJECT_TYPE.to_string(),
                addressings: vec![addressing()],
                claims: Vec::new(),
                state: serde_json::to_value(&env)
                    .unwrap_or_else(|_| serde_json::json!({})),
                announced_at: SystemTime::now(),
            })
            .await?;
        *self.publisher.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(announcer);
        Ok(())
    }

    async fn publish(&self, env: &Envelope) {
        let announcer = self
            .publisher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(announcer) = announcer else { return };
        let state =
            serde_json::to_value(env).unwrap_or_else(|_| serde_json::json!({}));
        if let Err(e) = announcer.update_state(addressing(), state).await {
            tracing::debug!(error = %e, "audio_receiver_bluetooth republish failed");
        }
    }

    /// Bring the receiver up when the persisted switch says on.
    pub async fn reconcile_on_load(self: &Arc<Self>) {
        let on = self.inner.lock().await.persisted.enabled;
        if on {
            let _ = self.start(false).await;
        }
    }

    /// Start (or try again). Returns the state after the attempt.
    async fn start(self: &Arc<Self>, from_retry: bool) -> Envelope {
        self.ensure_notes_task();
        let env = {
            let mut g = self.inner.lock().await;
            if !g.persisted.enabled || g.base == Base::Running {
                return self.envelope_of(&g);
            }
            if from_retry && !matches!(g.base, Base::Degraded(_)) {
                return self.envelope_of(&g);
            }
            if let Some(pending) = g.retry.take() {
                pending.abort();
            }
            g.base = Base::Starting;
            match self.bring_up(&mut g).await {
                Ok(()) => g.base = Base::Running,
                Err(why) => {
                    g.base = Base::Degraded(why.to_string());
                    self.schedule_retry(&mut g);
                }
            }
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        env
    }

    /// Connect, make the adapter ready and closed, and register. On failure
    /// nothing is left registered and the adapter is not left visible.
    async fn bring_up(
        self: &Arc<Self>,
        g: &mut Inner,
    ) -> Result<(), &'static str> {
        let bluez =
            self.connector.connect().await.map_err(|e| reason_of(&e))?;
        let mut adapter = bluez.adapter().await.map_err(|e| reason_of(&e))?;
        if !adapter.powered {
            bluez.set_powered(true).await.map_err(|e| reason_of(&e))?;
            adapter.powered = true;
            g.powered_by_us = true;
        }
        // Closed by default, every start: a window left open by an earlier run
        // (or by anything else) does not survive.
        self.gate.close();
        if adapter.discoverable {
            bluez
                .set_discoverable(false)
                .await
                .map_err(|e| reason_of(&e))?;
            adapter.discoverable = false;
        }
        if adapter.pairable {
            bluez.set_pairable(false).await.map_err(|e| reason_of(&e))?;
            adapter.pairable = false;
        }
        // A window that died with the plugin: the stack's own timer may have
        // closed it, in which case the adapter reads closed but the controller
        // can still be visible, and only a real change of state clears that.
        // Make one, then put the stack's own timeouts back.
        if g.persisted.restore_timeouts.is_some() && !adapter.discoverable {
            bluez
                .set_discoverable(true)
                .await
                .map_err(|e| reason_of(&e))?;
            bluez
                .set_discoverable(false)
                .await
                .map_err(|e| reason_of(&e))?;
        }
        if let Some((d, p)) = g.persisted.restore_timeouts {
            if bluez.set_timeouts(d, p).await.is_ok() {
                adapter.discoverable_timeout = d;
                adapter.pairable_timeout = p;
                g.persisted.restore_timeouts = None;
                let _ = state::save(&self.state_dir, &g.persisted);
            }
        }
        g.epoch += 1;
        let events = bluez.events();
        // The endpoint only. The agent is registered for a pairing window and
        // for nothing else: the stack makes the adapter pairable whenever a
        // default agent exists.
        if let Err(e) = bluez.register_endpoint().await {
            bluez.unregister_endpoint().await;
            return Err(reason_of(&e));
        }
        g.devices = bluez.devices().await.unwrap_or_default();
        g.adapter = Some(adapter);
        g.events = Some(self.spawn_events(events, g.epoch));
        g.bluez = Some(bluez);
        Ok(())
    }

    fn schedule_retry(self: &Arc<Self>, g: &mut Inner) {
        if let Some(old) = g.retry.take() {
            old.abort();
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        let after = self.cfg.retry_every;
        g.retry = Some(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            if let Some(rt) = weak.upgrade() {
                let _ = rt.start(true).await;
            }
        }));
    }

    fn spawn_events(
        self: &Arc<Self>,
        mut rx: tokio::sync::broadcast::Receiver<Event>,
        epoch: u64,
    ) -> JoinHandle<()> {
        let weak: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let event = match rx.recv().await {
                    Ok(e) => e,
                    Err(RecvError::Lagged(_)) => Event::Changed,
                    Err(RecvError::Closed) => break,
                };
                let Some(rt) = weak.upgrade() else { break };
                rt.on_event(epoch, event).await;
            }
        })
    }

    async fn on_event(self: &Arc<Self>, epoch: u64, event: Event) {
        let env = {
            let mut g = self.inner.lock().await;
            if g.epoch != epoch || g.base != Base::Running {
                return;
            }
            match event {
                Event::Changed => {
                    self.refresh(&mut g).await;
                    self.follow_remote(&mut g).await;
                }
                Event::Remote(_) => self.follow_remote(&mut g).await,
                Event::Paired(address) => {
                    if g.window.is_some() {
                        // Trusted, so the stack authorises the device's audio
                        // later with no agent (there is none outside the
                        // window). The first pairing then closes the window.
                        if let Some(bluez) = g.bluez.clone() {
                            if let Err(e) = bluez.trust(&address).await {
                                tracing::warn!(error = %e, "could not mark a newly paired device trusted");
                            }
                        }
                        self.end_window(&mut g, true).await;
                    }
                    self.refresh(&mut g).await;
                }
                Event::Gone => {
                    // The stack's registrations went with it, and so did any
                    // window it held. Nothing here can be unregistered.
                    self.gate.close();
                    if let Some(w) = g.window.take() {
                        w.timer.abort();
                    }
                    // The stream is over with the stack. The player is still
                    // told, or it would play the capture's silence.
                    self.end_stream(&mut g, false).await;
                    g.waiting = None;
                    g.blocked = None;
                    g.parked = None;
                    if let Some(retry) = g.stream_retry.take() {
                        retry.abort();
                    }
                    g.bluez = None;
                    g.adapter = None;
                    g.devices.clear();
                    g.remote = None;
                    g.volume_seen = None;
                    g.library.clear();
                    g.powered_by_us = false;
                    g.base = Base::Degraded(reason::UNAVAILABLE.to_string());
                    self.schedule_retry(&mut g);
                }
                Event::Back => {}
                Event::Transport { path, state } => {
                    self.on_transport(&mut g, path, state).await;
                }
            }
            self.envelope_of(&g)
        };
        self.publish(&env).await;
    }

    /// Read the adapter and the devices again.
    async fn refresh(&self, g: &mut Inner) {
        let Some(bluez) = g.bluez.clone() else { return };
        if let Ok(a) = bluez.adapter().await {
            g.adapter = Some(a);
        }
        // Outside a window the adapter is closed. If something else opened it
        // (another agent, another tool), the plugin closes it again: while the
        // receiver is enabled the plugin owns the adapter's visibility.
        if g.window.is_none() {
            if let Some(a) = g.adapter.clone() {
                if a.pairable || a.discoverable {
                    tracing::warn!(
                        pairable = a.pairable,
                        discoverable = a.discoverable,
                        "the adapter was opened outside a pairing window; closing it"
                    );
                    let _ = bluez.set_discoverable(false).await;
                    let _ = bluez.set_pairable(false).await;
                    if let Ok(a) = bluez.adapter().await {
                        g.adapter = Some(a);
                    }
                }
            }
        }
        if let Ok(d) = bluez.devices().await {
            g.devices = d;
        }
        // a stopped source that has gone is not waited for
        if let Some(parked) = &g.parked {
            let there = g.devices.iter().any(|d| {
                d.connected && d.address.eq_ignore_ascii_case(&parked.address)
            });
            if !there {
                g.parked = None;
            }
        }
    }

    /// Close the pairing window: the agent refuses from this moment, then the
    /// adapter stops being discoverable and pairable and gets back the
    /// stack's own timeouts.
    async fn end_window(&self, g: &mut Inner, abort_timer: bool) {
        self.gate.close();
        let Some(window) = g.window.take() else {
            return;
        };
        if abort_timer {
            window.timer.abort();
        }
        if let Some(bluez) = g.bluez.clone() {
            // Agent first: with none the stack makes the adapter unpairable
            // by itself, and the explicit calls below make sure.
            bluez.unregister_agent().await;
            let _ = bluez.set_discoverable(false).await;
            let _ = bluez.set_pairable(false).await;
            if bluez
                .set_timeouts(window.prev.0, window.prev.1)
                .await
                .is_ok()
                && g.persisted.restore_timeouts.take().is_some()
            {
                let _ = state::save(&self.state_dir, &g.persisted);
            }
            if let Ok(a) = bluez.adapter().await {
                g.adapter = Some(a);
            }
        }
    }

    async fn on_window_timeout(self: &Arc<Self>, epoch: u64) {
        let env = {
            let mut g = self.inner.lock().await;
            if g.window.as_ref().map(|w| w.epoch) != Some(epoch) {
                return;
            }
            // This is the timer itself: dropping its handle, not aborting it.
            self.end_window(&mut g, false).await;
            self.envelope_of(&g)
        };
        self.publish(&env).await;
    }

    /// Open the pairing window for `seconds`. Opening it again restarts it.
    pub async fn start_pairing(
        self: &Arc<Self>,
        seconds: u32,
    ) -> Result<Envelope, VerbError> {
        let env = {
            let mut g = self.inner.lock().await;
            if g.base != Base::Running {
                return Err(VerbError::Invalid(
                    "the Bluetooth receiver is not running; enable it first"
                        .into(),
                ));
            }
            let bluez = g.bluez.clone().ok_or_else(|| {
                VerbError::Invalid(
                    "the Bluetooth receiver is not running; enable it first"
                        .into(),
                )
            })?;
            // The stack's own timeouts, to put back. A window being restarted
            // keeps the ones from before the first.
            let prev = match g.window.take() {
                Some(w) => {
                    w.timer.abort();
                    w.prev
                }
                None => match bluez.adapter().await {
                    Ok(a) => (a.discoverable_timeout, a.pairable_timeout),
                    Err(_) => (180, 0),
                },
            };
            let refuse = |e: BtError| {
                VerbError::Invalid(format!("the Bluetooth stack refused: {e}"))
            };
            // Remember the stack's own timeouts on disk before touching them,
            // so a plugin that dies mid-window can put them back.
            if g.persisted.restore_timeouts.is_none() {
                g.persisted.restore_timeouts = Some(prev);
                state::save(&self.state_dir, &g.persisted)?;
            }
            // The agent is part of the window: registering it is what makes
            // the stack pairable, and it goes with the window.
            let opened = async {
                bluez
                    .set_timeouts(
                        seconds + STACK_MARGIN,
                        seconds + STACK_MARGIN,
                    )
                    .await?;
                bluez.register_agent(self.gate.clone()).await?;
                bluez.set_pairable(true).await?;
                bluez.set_discoverable(true).await
            }
            .await;
            if let Err(e) = opened {
                // Never leave half a window.
                self.gate.close();
                bluez.unregister_agent().await;
                let _ = bluez.set_discoverable(false).await;
                let _ = bluez.set_pairable(false).await;
                if bluez.set_timeouts(prev.0, prev.1).await.is_ok() {
                    g.persisted.restore_timeouts = None;
                    let _ = state::save(&self.state_dir, &g.persisted);
                }
                return Err(refuse(e));
            }
            self.gate.open();
            g.window_seq += 1;
            let epoch = g.window_seq;
            let weak: Weak<Self> = Arc::downgrade(self);
            let timer = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(u64::from(seconds)))
                    .await;
                if let Some(rt) = weak.upgrade() {
                    rt.on_window_timeout(epoch).await;
                }
            });
            let until_ms = now_ms() + u64::from(seconds) * 1000;
            g.window = Some(Window {
                until_ms,
                prev,
                timer,
                epoch,
            });
            self.refresh(&mut g).await;
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// Close the pairing window now. Safe when none is open.
    pub async fn stop_pairing(&self) -> Result<Envelope, VerbError> {
        let env = {
            let mut g = self.inner.lock().await;
            self.end_window(&mut g, true).await;
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// Forget a device: disconnect it and drop its pairing.
    pub async fn forget_device(
        &self,
        address: &str,
    ) -> Result<Envelope, VerbError> {
        let env = {
            let mut g = self.inner.lock().await;
            let running = g.base == Base::Running;
            let bluez = g.bluez.clone();
            let (true, Some(bluez)) = (running, bluez) else {
                return Err(VerbError::Invalid(
                    "the Bluetooth receiver is not running; enable it first"
                        .into(),
                ));
            };
            if !g
                .devices
                .iter()
                .any(|d| d.address.eq_ignore_ascii_case(address))
            {
                return Err(VerbError::Invalid("no such device".into()));
            }
            bluez.remove_device(address).await.map_err(|e| {
                VerbError::Invalid(format!("the Bluetooth stack refused: {e}"))
            })?;
            self.refresh(&mut g).await;
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// Withdraw the registrations and close the adapter. The persisted switch
    /// is left as it is, so a restart brings the receiver back.
    pub async fn shutdown(&self) {
        let mut g = self.inner.lock().await;
        self.stop_locked(&mut g).await;
    }

    /// Read the connected phone's player and volume again, and act on what
    /// changed. The phone is the one being streamed from, else the first
    /// connected one that has a player or a volume.
    async fn follow_remote(&self, g: &mut Inner) {
        let Some(bluez) = g.bluez.clone() else {
            g.remote = None;
            return;
        };
        let wanted: Vec<DeviceBrief> = match &g.stream {
            Some(r) => vec![r.device.clone()],
            None => g
                .devices
                .iter()
                .filter(|d| d.connected)
                .map(|d| DeviceBrief {
                    address: d.address.clone(),
                    name: d.name.clone(),
                })
                .collect(),
        };
        let mut found = None;
        for device in wanted {
            match bluez.remote(&device.address).await {
                Ok(info) if info.volume.is_some() || info.player.is_some() => {
                    found = Some(Remote { device, info });
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!(error = %e, "the phone's controls could not be read");
                }
            }
        }
        let same = match (&g.remote, &found) {
            (Some(a), Some(b)) => a.device.address == b.device.address,
            _ => false,
        };
        if !same {
            g.library.clear();
        }
        g.remote = found;
        self.apply_remote(g).await;
    }

    /// Carry what the phone says into the player: the track it names becomes
    /// what the capture shows, and a change of its volume moves the player's.
    /// Only while the phone's own stream is the one being played.
    async fn apply_remote(&self, g: &mut Inner) {
        let (Some(running), Some(remote)) =
            (g.stream.as_ref(), g.remote.as_ref())
        else {
            return;
        };
        if !remote
            .device
            .address
            .eq_ignore_ascii_case(&running.device.address)
        {
            return;
        }
        let tags = match &remote.info.player {
            Some(p) => Tags::for_track(&p.track, &running.device.name),
            None => Tags::for_device(&running.device.name),
        };
        if running.stream.tags() != tags {
            running.stream.set_tags(tags);
        }
        running
            .stream
            .set_progress(remote.info.player.as_ref().and_then(|p| {
                let duration = u64::from(p.track.duration_ms?);
                (duration > 0).then(|| ProgressSample {
                    position_ms: u64::from(p.position_ms.unwrap_or(0)),
                    duration_ms: duration,
                    sampled_at: tokio::time::Instant::now(),
                    playing: p.status == PlayStatus::Playing,
                })
            }));
        let Some(raw) = remote.info.volume else {
            return;
        };
        let moved = g.volume_seen.is_some_and(|before| before != raw);
        g.volume_seen = Some(raw);
        if moved {
            if let Err(e) = self.audio.player.set_volume(percent_of(raw)).await
            {
                tracing::warn!(error = %e, "the phone's volume did not reach the player");
            }
        }
    }

    /// Send a command to the connected phone's player.
    pub async fn control(
        &self,
        command: PlayerCommand,
    ) -> Result<Envelope, VerbError> {
        let env = {
            let mut g = self.inner.lock().await;
            let bluez = g.bluez.clone();
            let (true, Some(bluez)) = (g.base == Base::Running, bluez) else {
                return Err(VerbError::Invalid(
                    "the Bluetooth receiver is not running; enable it first"
                        .into(),
                ));
            };
            self.follow_remote(&mut g).await;
            let Some(address) = g
                .remote
                .as_ref()
                .filter(|r| r.info.player.is_some())
                .map(|r| r.device.address.clone())
            else {
                return Err(VerbError::Invalid(
                    "no connected device has a player to control".into(),
                ));
            };
            bluez.control(&address, command).await.map_err(|e| match e {
                BtError::NotFound => VerbError::Invalid(
                    "no connected device has a player to control".into(),
                ),
                other => VerbError::Remote(format!(
                    "the device or the Bluetooth stack did not take the command: {other}"
                )),
            })?;
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// Let go of the key a seek holds the phone's player on, if one does.
    /// The seek in progress is over: its chase stops at its next look.
    async fn release_seek(&self, g: &mut Inner) {
        let Some(hold) = g.seek.take() else {
            return;
        };
        let Some(bluez) = g.bluez.clone() else {
            return;
        };
        if let Err(e) =
            bluez.control(&hold.address, PlayerCommand::Release).await
        {
            tracing::warn!(error = %e, "the phone's player could not be let go of after a seek");
        }
    }

    /// Take the phone's player to `position_ms` in its track. The way is the
    /// phone's own: the player holds a fast forward when the position is
    /// ahead and a rewind when it is behind, and lets go when the phone
    /// reports the position or one past it. A seek in progress is let go of
    /// first. The answer is that the phone took the key; the rest goes on
    /// in the background, and what the phone reports on the way reaches the
    /// player as it always does.
    pub async fn seek(
        self: &Arc<Self>,
        position_ms: u32,
    ) -> Result<Envelope, VerbError> {
        let env = {
            let mut g = self.inner.lock().await;
            let bluez = g.bluez.clone();
            let (true, Some(bluez)) = (g.base == Base::Running, bluez) else {
                return Err(VerbError::Invalid(
                    "the Bluetooth receiver is not running; enable it first"
                        .into(),
                ));
            };
            // The seek before this one is over before anything is asked of
            // the phone: it is never left in forward-seek or reverse-seek.
            self.release_seek(&mut g).await;
            self.follow_remote(&mut g).await;
            let Some((address, player)) = g.remote.as_ref().and_then(|r| {
                Some((r.device.address.clone(), r.info.player.clone()?))
            }) else {
                return Err(VerbError::Invalid(
                    "no connected device has a player to control".into(),
                ));
            };
            let Some(now) = player.position_ms else {
                return Err(VerbError::Invalid(
                    "the device does not say where it is in the track".into(),
                ));
            };
            if player
                .track
                .duration_ms
                .is_some_and(|length| position_ms > length)
            {
                return Err(VerbError::Invalid(
                    "the position is past the end of the track".into(),
                ));
            }
            let way = match position_ms.cmp(&now) {
                std::cmp::Ordering::Greater => Way::Forward,
                std::cmp::Ordering::Less => Way::Back,
                // Already there: nothing to hold.
                std::cmp::Ordering::Equal => return Ok(self.envelope_of(&g)),
            };
            bluez.control(&address, way.key()).await.map_err(|e| match e {
                BtError::NotFound => VerbError::Invalid(
                    "no connected device has a player to control".into(),
                ),
                other => VerbError::Remote(format!(
                    "the device or the Bluetooth stack did not take the seek: {other}"
                )),
            })?;
            g.seek_seq += 1;
            let seq = g.seek_seq;
            g.seek = Some(SeekHold { seq, address });
            let this = Arc::clone(self);
            tokio::spawn(async move {
                this.chase(seq, way, position_ms).await;
            });
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// Hold the key until the phone reports `target_ms` or a position past
    /// it, then let go. Presses again when the position does not move while
    /// the key is down. Lets go, and ends, when the phone or its player is
    /// gone, when the key cannot be pressed again, and at [`SEEK_LIMIT`].
    /// Ends without a word when another seek or a stop has taken over.
    async fn chase(self: Arc<Self>, seq: u64, way: Way, target_ms: u32) {
        let started = tokio::time::Instant::now();
        let mut last: Option<u32> = None;
        let mut moved_at = started;
        loop {
            tokio::time::sleep(SEEK_POLL).await;
            let mut g = self.inner.lock().await;
            let Some(address) = g
                .seek
                .as_ref()
                .filter(|h| h.seq == seq)
                .map(|h| h.address.clone())
            else {
                return;
            };
            self.follow_remote(&mut g).await;
            let position = g
                .remote
                .as_ref()
                .filter(|r| r.device.address.eq_ignore_ascii_case(&address))
                .and_then(|r| r.info.player.as_ref())
                .and_then(|p| p.position_ms);
            let Some(position) = position else {
                tracing::warn!(
                    "the phone stopped saying where it is during a seek"
                );
                self.release_seek(&mut g).await;
                return;
            };
            if way.reached(position, target_ms) {
                self.release_seek(&mut g).await;
                return;
            }
            if started.elapsed() >= SEEK_LIMIT {
                tracing::warn!("a seek did not reach its position in time");
                self.release_seek(&mut g).await;
                return;
            }
            if last != Some(position) {
                last = Some(position);
                moved_at = tokio::time::Instant::now();
            } else if moved_at.elapsed() >= SEEK_STALL {
                let Some(bluez) = g.bluez.clone() else {
                    return;
                };
                if let Err(e) = bluez.control(&address, way.key()).await {
                    tracing::warn!(error = %e, "the phone did not take a seek key again");
                    self.release_seek(&mut g).await;
                    return;
                }
                moved_at = tokio::time::Instant::now();
            }
        }
    }

    /// Set the phone's volume, 0 to 100 on the player's scale. The phone is
    /// told through the stack; what the stack then reports back is not taken
    /// for the phone moving its own slider.
    pub async fn set_volume(&self, percent: u8) -> Result<Envelope, VerbError> {
        let env = {
            let mut g = self.inner.lock().await;
            let bluez = g.bluez.clone();
            let (true, Some(bluez)) = (g.base == Base::Running, bluez) else {
                return Err(VerbError::Invalid(
                    "the Bluetooth receiver is not running; enable it first"
                        .into(),
                ));
            };
            self.follow_remote(&mut g).await;
            let Some(address) = g
                .remote
                .as_ref()
                .filter(|r| r.info.volume.is_some())
                .map(|r| r.device.address.clone())
            else {
                return Err(VerbError::Invalid(
                    "no connected device has a volume to set".into(),
                ));
            };
            let raw = raw_of(percent);
            // Before the write: the stack's report of it is ours, not the
            // phone's.
            g.volume_seen = Some(raw);
            bluez.set_remote_volume(&address, raw).await.map_err(|e| {
                match e {
                    BtError::NotFound => VerbError::Invalid(
                        "no connected device has a volume to set".into(),
                    ),
                    other => VerbError::Remote(format!(
                        "the device or the Bluetooth stack did not take the volume: {other}"
                    )),
                }
            })?;
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// The device whose library is browsed: a connected phone whose player
    /// the phone lets be browsed.
    fn browse_target(g: &Inner) -> Option<String> {
        g.remote
            .as_ref()
            .filter(|r| r.info.player.as_ref().is_some_and(|p| p.browsable))
            .map(|r| r.device.address.clone())
    }

    /// The entries of the folder the phone's player is open at. A phone that
    /// does not let its player be browsed lists nothing.
    pub async fn list_items(&self) -> Result<Listing, VerbError> {
        let mut g = self.inner.lock().await;
        let bluez = g.bluez.clone();
        let (true, Some(bluez)) = (g.base == Base::Running, bluez) else {
            return Err(VerbError::Invalid(
                "the Bluetooth receiver is not running; enable it first".into(),
            ));
        };
        self.follow_remote(&mut g).await;
        let Some(address) = Self::browse_target(&g) else {
            return Ok(Listing::default());
        };
        let listing = match bluez.list_items(&address).await {
            Ok(l) => l,
            Err(BtError::NotFound) => return Ok(Listing::default()),
            Err(other) => {
                return Err(VerbError::Remote(format!(
                    "the phone's library could not be listed: {other}"
                )))
            }
        };
        for item in &listing.items {
            g.library
                .insert(item.path.clone(), (item.kind, item.playable));
        }
        Ok(listing)
    }

    /// Open a folder a listing gave, and list what is in it.
    pub async fn open_folder(&self, path: &str) -> Result<Listing, VerbError> {
        {
            let mut g = self.inner.lock().await;
            let bluez = g.bluez.clone();
            let (true, Some(bluez)) = (g.base == Base::Running, bluez) else {
                return Err(VerbError::Invalid(
                    "the Bluetooth receiver is not running; enable it first"
                        .into(),
                ));
            };
            self.follow_remote(&mut g).await;
            let Some(address) = Self::browse_target(&g) else {
                return Err(VerbError::Invalid(
                    "no connected device lets its player be browsed".into(),
                ));
            };
            match g.library.get(path) {
                Some((ItemKind::Folder, _)) => {}
                Some(_) => {
                    return Err(VerbError::Invalid(
                        "that entry is not a folder".into(),
                    ))
                }
                None => {
                    return Err(VerbError::Invalid(
                        "that is not an entry the phone's library listed"
                            .into(),
                    ))
                }
            }
            bluez
                .open_folder(&address, path)
                .await
                .map_err(|e| match e {
                    BtError::NotFound => VerbError::Invalid(
                        "no connected device lets its player be browsed".into(),
                    ),
                    other => VerbError::Remote(format!(
                        "the phone's folder did not open: {other}"
                    )),
                })?;
        }
        self.list_items().await
    }

    /// Play an item a listing gave.
    pub async fn play_item(&self, path: &str) -> Result<Envelope, VerbError> {
        let env = {
            let mut g = self.inner.lock().await;
            let bluez = g.bluez.clone();
            let (true, Some(bluez)) = (g.base == Base::Running, bluez) else {
                return Err(VerbError::Invalid(
                    "the Bluetooth receiver is not running; enable it first"
                        .into(),
                ));
            };
            self.follow_remote(&mut g).await;
            let Some(address) = Self::browse_target(&g) else {
                return Err(VerbError::Invalid(
                    "no connected device lets its player be browsed".into(),
                ));
            };
            match g.library.get(path) {
                Some((_, true)) => {}
                Some(_) => {
                    return Err(VerbError::Invalid(
                        "that entry cannot be played".into(),
                    ))
                }
                None => {
                    return Err(VerbError::Invalid(
                        "that is not an entry the phone's library listed"
                            .into(),
                    ))
                }
            }
            bluez.play_item(&address, path).await.map_err(|e| match e {
                BtError::NotFound => VerbError::Invalid(
                    "no connected device lets its player be browsed".into(),
                ),
                other => VerbError::Remote(format!(
                    "the phone did not take the item: {other}"
                )),
            })?;
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// Start the task that hears from running streams, once.
    fn ensure_notes_task(self: &Arc<Self>) {
        let Some(mut rx) = self
            .notes_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        let weak: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(note) = rx.recv().await {
                let Some(rt) = weak.upgrade() else { break };
                rt.on_note(note).await;
            }
        });
    }

    /// A transport changed state.
    async fn on_transport(
        self: &Arc<Self>,
        g: &mut Inner,
        path: String,
        state: TransportState,
    ) {
        let address = device_of_transport(&path).unwrap_or_default();
        if let Some(parked) = g.parked.as_mut() {
            if parked.address.eq_ignore_ascii_case(&address) {
                match state {
                    // within the grace the source is asking again, and is
                    // held; after it, a start is a new play
                    TransportState::Pending | TransportState::Active
                        if parked.asked
                            || parked.since.elapsed()
                                <= self.cfg.park_grace =>
                    {
                        parked.asked = true;
                        return;
                    }
                    TransportState::Pending | TransportState::Active => {
                        g.parked = None;
                    }
                    // a transport that has only just been set up says idle;
                    // idle after asking is the source giving up
                    TransportState::Idle if !parked.asked => return,
                    TransportState::Idle => g.parked = None,
                }
            }
        }
        match state {
            TransportState::Pending | TransportState::Active => {
                if g.stream.is_none()
                    && g.waiting.as_deref() != Some(path.as_str())
                {
                    self.try_stream(g, &path).await;
                }
            }
            TransportState::Idle => {
                if g.stream.as_ref().is_some_and(|r| r.stream.path() == path) {
                    // the source stopped: what is held plays out first
                    self.end_stream(g, true).await;
                }
                if g.waiting.as_deref() == Some(path.as_str()) {
                    g.waiting = None;
                    g.blocked = None;
                    if let Some(retry) = g.stream_retry.take() {
                        retry.abort();
                    }
                }
            }
        }
    }

    /// A source at `path` wants to stream: take it if it can be played, and
    /// say why not if it cannot.
    async fn try_stream(self: &Arc<Self>, g: &mut Inner, path: &str) {
        let Some(bluez) = g.bluez.clone() else { return };
        let address = device_of_transport(path).unwrap_or_default();
        let name = g
            .devices
            .iter()
            .find(|d| d.address.eq_ignore_ascii_case(&address))
            .map(|d| d.name.clone())
            .unwrap_or_else(|| address.clone());
        g.stream_seq += 1;
        match Stream::start(
            &self.audio,
            bluez,
            path,
            &name,
            g.stream_seq,
            self.notes_tx.clone(),
            self.cfg.watch_every,
        )
        .await
        {
            Ok(stream) => {
                g.stream = Some(Running {
                    stream,
                    device: DeviceBrief { address, name },
                    since_ms: now_ms(),
                });
                // What the phone says of itself is looked at as the stream
                // starts: its volume now is the one it started with (not a
                // change), and the track it names is what the capture shows.
                g.volume_seen = None;
                self.follow_remote(g).await;
                g.blocked = None;
                g.waiting = None;
                if let Some(retry) = g.stream_retry.take() {
                    retry.abort();
                }
            }
            Err(why) => {
                tracing::info!(
                    reason = why,
                    "a source wants to stream and is not taken"
                );
                g.blocked = Some(why.to_string());
                g.waiting = Some(path.to_string());
                self.schedule_stream_retry(g, path.to_string());
            }
        }
    }

    /// Ask again, now and then, while a source is waiting to be played.
    fn schedule_stream_retry(self: &Arc<Self>, g: &mut Inner, path: String) {
        if let Some(old) = g.stream_retry.take() {
            old.abort();
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        let every = self.cfg.stream_retry_every;
        g.stream_retry = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(rt) = weak.upgrade() else { return };
                let env = {
                    let mut g = rt.inner.lock().await;
                    if g.base != Base::Running
                        || g.stream.is_some()
                        || g.waiting.as_deref() != Some(path.as_str())
                    {
                        return;
                    }
                    rt.try_stream(&mut g, &path).await;
                    if g.stream.is_none() {
                        continue;
                    }
                    rt.envelope_of(&g)
                };
                rt.publish(&env).await;
                return;
            }
        }));
    }

    /// End the stream in progress, if there is one.
    async fn end_stream(&self, g: &mut Inner, drain: bool) {
        g.volume_seen = None;
        if let Some(running) = g.stream.take() {
            running.stream.finish(drain, &self.audio).await;
        }
    }

    /// A running stream ended on its own.
    async fn on_note(self: &Arc<Self>, note: Note) {
        let env = {
            let mut g = self.inner.lock().await;
            if g.stream.as_ref().map(|r| r.stream.id()) != Some(note.id) {
                return;
            }
            let ended = g.stream.as_ref().map(|r| r.device.address.clone());
            self.end_stream(&mut g, note.end.drains()).await;
            if note.end == End::PlayerEnded {
                g.parked = ended.map(|address| Parked {
                    address,
                    asked: false,
                    since: tokio::time::Instant::now(),
                });
            }
            match &note.end {
                // A source that is simply done, and an operator who stopped
                // the capture, leave nothing to explain.
                End::SourceEnded | End::PlayerEnded | End::PlayerGone => {}
                End::DeviceFailed(why) => {
                    tracing::warn!(error = %why, "the stream ended: the device failed");
                    g.blocked =
                        Some(crate::stream::refusal::LOOPBACK.to_string());
                }
                End::UnsupportedRate(hz) => {
                    tracing::warn!(
                        hz,
                        "the stream ended: a rate the sink does not serve"
                    );
                    g.blocked = Some("unsupported_rate".to_string());
                }
            }
            self.envelope_of(&g)
        };
        self.publish(&env).await;
    }

    async fn stop_locked(&self, g: &mut Inner) {
        if let Some(pending) = g.retry.take() {
            pending.abort();
        }
        if let Some(events) = g.events.take() {
            events.abort();
        }
        g.epoch += 1;
        if let Some(retry) = g.stream_retry.take() {
            retry.abort();
        }
        // A key the phone's player is held on is let go before the stack is.
        self.release_seek(g).await;
        // A stream in progress is given back and taken out of the player
        // before anything is withdrawn.
        self.end_stream(g, false).await;
        g.waiting = None;
        g.blocked = None;
        g.parked = None;
        self.end_window(g, true).await;
        if let Some(bluez) = g.bluez.take() {
            bluez.unregister_endpoint().await;
            // Leave the radio as it was found.
            if g.powered_by_us {
                let _ = bluez.set_powered(false).await;
            }
        }
        g.powered_by_us = false;
        g.devices.clear();
        g.remote = None;
        g.volume_seen = None;
        g.library.clear();
        g.adapter = None;
        self.gate.close();
        g.base = Base::Disabled;
    }

    /// Turn the receiver on and persist the switch.
    pub async fn enable(self: &Arc<Self>) -> Result<Envelope, VerbError> {
        {
            let mut g = self.inner.lock().await;
            if !g.persisted.enabled {
                g.persisted.enabled = true;
                state::save(&self.state_dir, &g.persisted)?;
            }
        }
        Ok(self.start(false).await)
    }

    /// Turn the receiver off: close any window, withdraw both registrations,
    /// leave the adapter as found, and persist the switch. Pairings are kept.
    pub async fn disable(&self) -> Result<Envelope, VerbError> {
        let env = {
            let mut g = self.inner.lock().await;
            self.stop_locked(&mut g).await;
            if g.persisted.enabled {
                g.persisted.enabled = false;
                state::save(&self.state_dir, &g.persisted)?;
            }
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// Answer one verb with its payload.
    pub async fn dispatch_verb(
        self: &Arc<Self>,
        verb: &str,
        payload: &[u8],
    ) -> Result<Vec<u8>, VerbError> {
        let listing = |l: Listing| {
            let mut body = serde_json::to_value(l).unwrap_or_default();
            body["v"] = serde_json::json!(1);
            body
        };
        let body = match verb {
            "receiver.bluetooth.list_items" => {
                listing(self.list_items().await?)
            }
            "receiver.bluetooth.open_folder" => listing(
                self.open_folder(&parse_path(payload, "open_folder")?)
                    .await?,
            ),
            _ => {
                let env = match verb {
                    "receiver.bluetooth.get_state" => self.get_state().await,
                    "receiver.bluetooth.enable" => self.enable().await?,
                    "receiver.bluetooth.disable" => self.disable().await?,
                    "receiver.bluetooth.start_pairing" => {
                        self.start_pairing(parse_pairing(payload)?).await?
                    }
                    "receiver.bluetooth.stop_pairing" => {
                        self.stop_pairing().await?
                    }
                    "receiver.bluetooth.forget_device" => {
                        self.forget_device(&parse_forget(payload)?).await?
                    }
                    "receiver.bluetooth.control" => {
                        self.control(parse_control(payload)?).await?
                    }
                    "receiver.bluetooth.set_volume" => {
                        self.set_volume(parse_volume(payload)?).await?
                    }
                    "receiver.bluetooth.seek" => {
                        self.seek(parse_seek(payload)?).await?
                    }
                    "receiver.bluetooth.play_item" => {
                        self.play_item(&parse_path(payload, "play_item")?)
                            .await?
                    }
                    other => return Err(VerbError::Unknown(other.to_string())),
                };
                serde_json::json!({ "v": 1, "state": env })
            }
        };
        Ok(serde_json::to_vec(&body).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bluez::fake::{adapter, FakeBluez, FakeConnector};
    use evo_plugin_sdk::contract::ReportError;
    use std::sync::Mutex as TestMutex;

    #[derive(Default)]
    struct Capturing {
        announces: TestMutex<Vec<SubjectAnnouncement>>,
        updates: TestMutex<Vec<serde_json::Value>>,
    }

    impl std::fmt::Debug for Capturing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Capturing").finish_non_exhaustive()
        }
    }

    type Report<'a> = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<(), ReportError>>
                + Send
                + 'a,
        >,
    >;

    impl SubjectAnnouncer for Capturing {
        fn announce(&self, a: SubjectAnnouncement) -> Report<'_> {
            Box::pin(async move {
                self.announces.lock().unwrap().push(a);
                Ok(())
            })
        }
        fn retract(
            &self,
            _a: ExternalAddressing,
            _r: Option<String>,
        ) -> Report<'_> {
            Box::pin(async move { Ok(()) })
        }
        fn update_state(
            &self,
            _a: ExternalAddressing,
            state: serde_json::Value,
        ) -> Report<'_> {
            Box::pin(async move {
                self.updates.lock().unwrap().push(state);
                Ok(())
            })
        }
    }

    struct Rig {
        rt: Arc<BluetoothRuntime>,
        bt: Arc<FakeBluez>,
        conn: Arc<FakeConnector>,
        ann: Arc<Capturing>,
        dir: tempfile::TempDir,
        player: Arc<crate::player::fake::FakePlayer>,
        written: Arc<std::sync::Mutex<Vec<i16>>>,
    }

    fn cfg() -> RuntimeConfig {
        RuntimeConfig {
            retry_every: Duration::from_millis(500),
            watch_every: Duration::from_millis(100),
            stream_retry_every: Duration::from_millis(500),
            park_grace: Duration::from_millis(500),
        }
    }

    async fn rig_over(bt: Arc<FakeBluez>, dir: tempfile::TempDir) -> Rig {
        rig_with(bt, dir, cfg(), crate::sink::fake::FakePcm::new()).await
    }

    async fn rig_with(
        bt: Arc<FakeBluez>,
        dir: tempfile::TempDir,
        cfg: RuntimeConfig,
        (pcm, written): (
            crate::sink::fake::FakePcm,
            Arc<std::sync::Mutex<Vec<i16>>>,
        ),
    ) -> Rig {
        let conn = FakeConnector::to(&bt);
        let player = crate::player::fake::FakePlayer::new();
        let audio = Audio {
            player: player.clone(),
            pcm: crate::sink::fake::FakeOpener::repeating(pcm),
        };
        let rt = Arc::new(BluetoothRuntime::open(
            dir.path(),
            cfg,
            conn.clone(),
            audio,
        ));
        let ann = Arc::new(Capturing::default());
        rt.attach_subject_publisher(ann.clone()).await.unwrap();
        Rig {
            rt,
            bt,
            conn,
            ann,
            dir,
            player,
            written,
        }
    }

    async fn rig() -> Rig {
        rig_over(
            FakeBluez::new(Some(adapter(true))),
            tempfile::tempdir().unwrap(),
        )
        .await
    }

    async fn settle() {
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn word(e: &Envelope) -> &'static str {
        e.state
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_receiver_is_disabled_and_touches_nothing() {
        let r = rig().await;
        let e = r.rt.get_state().await;
        assert_eq!(word(&e), "disabled");
        assert!(!e.enabled);
        assert!(e.devices.is_empty() && e.pairing.is_none());
        assert!(r.bt.calls().is_empty());
        assert_eq!(
            r.conn.connects.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test(start_paused = true)]
    async fn enabling_registers_and_does_not_make_the_device_visible() {
        let r = rig().await;
        let e = r.rt.enable().await.unwrap();
        assert_eq!(word(&e), "ready");
        assert!(e.enabled && e.adapter.present && e.adapter.powered);
        assert_eq!(e.friendly_name, "testspeaker");
        let calls = r.bt.calls();
        assert!(
            calls.contains(&"register_endpoint".to_string()),
            "{calls:?}"
        );
        assert!(
            !calls.contains(&"register_agent".to_string()),
            "no agent outside a pairing window: the stack makes the adapter pairable for one"
        );
        assert!(r.bt.st.lock().unwrap().gate.is_none());
        assert!(
            !calls
                .iter()
                .any(|c| c == "discoverable=true" || c == "pairable=true"),
            "enabling alone must not open the adapter: {calls:?}"
        );
        let a = r.bt.adapter_now();
        assert!(!a.discoverable && !a.pairable);
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_left_open_is_closed_at_every_start() {
        let mut a = adapter(true);
        a.discoverable = true;
        a.pairable = true;
        let r = rig_over(FakeBluez::new(Some(a)), tempfile::tempdir().unwrap())
            .await;
        r.rt.enable().await.unwrap();
        let a = r.bt.adapter_now();
        assert!(
            !a.discoverable && !a.pairable,
            "the adapter must come up closed"
        );
        assert!(r.bt.pair("AA:BB:CC:DD:EE:01", "intruder").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_radio_that_was_off_is_powered_on_and_put_back_off() {
        let r = rig_over(
            FakeBluez::new(Some(adapter(false))),
            tempfile::tempdir().unwrap(),
        )
        .await;
        let e = r.rt.enable().await.unwrap();
        assert_eq!(word(&e), "ready");
        assert!(r.bt.adapter_now().powered);
        r.rt.disable().await.unwrap();
        assert!(!r.bt.adapter_now().powered, "left as found");
    }

    #[tokio::test(start_paused = true)]
    async fn a_radio_that_was_on_is_left_on() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.disable().await.unwrap();
        assert!(r.bt.adapter_now().powered);
        assert!(!r.bt.calls().iter().any(|c| c == "powered=false"));
    }

    #[tokio::test(start_paused = true)]
    async fn no_adapter_is_degraded_and_found_when_it_arrives() {
        let r =
            rig_over(FakeBluez::new(None), tempfile::tempdir().unwrap()).await;
        let e = r.rt.enable().await.unwrap();
        assert_eq!(word(&e), "degraded");
        assert_eq!(e.reason.as_deref(), Some(reason::NO_ADAPTER));
        assert!(!e.adapter.present);
        assert!(!r.bt.calls().contains(&"register_endpoint".to_string()));
        r.bt.st.lock().unwrap().adapter = Some(adapter(true));
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(word(&r.rt.get_state().await), "ready");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stack_that_is_not_there_is_degraded_and_found_when_it_is() {
        let r = rig().await;
        r.conn.set(Err(BtError::Unavailable("no bus".into())));
        let e = r.rt.enable().await.unwrap();
        assert_eq!(e.reason.as_deref(), Some(reason::UNAVAILABLE));
        r.conn.set(Ok(r.bt.clone()));
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(word(&r.rt.get_state().await), "ready");
        assert!(r.bt.st.lock().unwrap().endpoint);
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_radio_is_reported_and_never_unblocked_by_us() {
        let r = rig_over(
            FakeBluez::new(Some(adapter(false))),
            tempfile::tempdir().unwrap(),
        )
        .await;
        r.bt.st.lock().unwrap().blocked = true;
        let e = r.rt.enable().await.unwrap();
        assert_eq!(e.reason.as_deref(), Some(reason::BLOCKED));
        assert!(!e.adapter.powered);
        assert!(!r.bt.st.lock().unwrap().endpoint);
        r.bt.st.lock().unwrap().blocked = false;
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(word(&r.rt.get_state().await), "ready");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_endpoint_leaves_nothing_registered_and_the_adapter_closed(
    ) {
        let r = rig().await;
        r.bt.st.lock().unwrap().refuse_register = true;
        let e = r.rt.enable().await.unwrap();
        assert_eq!(e.reason.as_deref(), Some(reason::ENDPOINT_REFUSED));
        let s = r.bt.st.lock().unwrap();
        assert!(!s.endpoint && s.gate.is_none());
        assert!(!s.adapter.as_ref().unwrap().pairable);
    }

    #[tokio::test(start_paused = true)]
    async fn the_pairing_window_opens_the_adapter_and_the_agent() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        let before = now_ms();
        let e = r.rt.start_pairing(120).await.unwrap();
        assert_eq!(word(&e), "pairing");
        let until = e.pairing.as_ref().unwrap().until_ms;
        assert!(
            until >= before + 119_000 && until <= before + 121_000,
            "{until} vs {before}"
        );
        let a = r.bt.adapter_now();
        assert!(a.discoverable && a.pairable);
        assert_eq!((a.discoverable_timeout, a.pairable_timeout), (125, 125));
        let gate = r.bt.st.lock().unwrap().gate.clone().unwrap();
        assert!(gate.is_open());
        r.bt.pair("AA:BB:CC:DD:EE:01", "phone")
            .expect("inside the window");
    }

    #[tokio::test(start_paused = true)]
    async fn the_window_closes_on_request_and_puts_the_stacks_timeouts_back() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(60).await.unwrap();
        let e = r.rt.stop_pairing().await.unwrap();
        assert_eq!(word(&e), "ready");
        let a = r.bt.adapter_now();
        assert!(!a.discoverable && !a.pairable);
        assert_eq!((a.discoverable_timeout, a.pairable_timeout), (180, 0));
        assert!(
            r.bt.st.lock().unwrap().gate.is_none(),
            "the agent goes with the window"
        );
        assert_eq!(state::load(r.dir.path()).restore_timeouts, None);
        // closing again changes nothing
        assert_eq!(word(&r.rt.stop_pairing().await.unwrap()), "ready");
    }

    #[tokio::test(start_paused = true)]
    async fn the_window_closes_by_itself() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(30).await.unwrap();
        tokio::time::sleep(Duration::from_secs(29)).await;
        assert_eq!(word(&r.rt.get_state().await), "pairing");
        tokio::time::sleep(Duration::from_secs(2)).await;
        settle().await;
        let e = r.rt.get_state().await;
        assert_eq!(word(&e), "ready");
        assert!(e.pairing.is_none());
        let a = r.bt.adapter_now();
        assert!(!a.discoverable && !a.pairable);
        assert_eq!((a.discoverable_timeout, a.pairable_timeout), (180, 0));
        assert!(r.bt.pair("AA:BB:CC:DD:EE:02", "late").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_pairing_closes_the_window() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(120).await.unwrap();
        r.bt.pair("AA:BB:CC:DD:EE:01", "phone").unwrap();
        settle().await;
        let e = r.rt.get_state().await;
        assert_eq!(word(&e), "ready");
        assert!(e.pairing.is_none());
        assert_eq!(e.devices.len(), 1);
        assert!(e.devices[0].paired);
        let a = r.bt.adapter_now();
        assert!(!a.discoverable && !a.pairable);
        // a second device now finds the door shut
        assert!(r.bt.pair("AA:BB:CC:DD:EE:02", "second").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn outside_the_window_nothing_pairs_there_is_no_agent_and_the_adapter_is_shut(
    ) {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        assert!(
            r.bt.st.lock().unwrap().gate.is_none(),
            "no agent: the stack would make the adapter pairable for it"
        );
        assert_eq!(
            r.bt.pair("AA:BB:CC:DD:EE:01", "stranger"),
            Err("the adapter is not pairable")
        );
        assert!(r.rt.get_state().await.devices.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_agent_registered_by_something_else_does_not_leave_the_adapter_open(
    ) {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        // another tool registers its own agent: the stack makes the adapter
        // pairable, and tells us something changed
        r.bt.st.lock().unwrap().adapter.as_mut().unwrap().pairable = true;
        r.bt.st
            .lock()
            .unwrap()
            .adapter
            .as_mut()
            .unwrap()
            .discoverable = true;
        r.bt.send(Event::Changed);
        settle().await;
        let a = r.bt.adapter_now();
        assert!(
            !a.pairable && !a.discoverable,
            "the plugin owns the adapter's visibility while enabled"
        );
        assert_eq!(
            r.bt.pair("AA:BB:CC:DD:EE:01", "stranger"),
            Err("the adapter is not pairable")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_agent_exists_only_while_the_window_is_open() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        assert!(r.bt.st.lock().unwrap().gate.is_none());
        r.rt.start_pairing(60).await.unwrap();
        assert!(r.bt.st.lock().unwrap().gate.is_some());
        assert!(r.bt.adapter_now().pairable);
        r.rt.stop_pairing().await.unwrap();
        assert!(r.bt.st.lock().unwrap().gate.is_none());
        assert!(!r.bt.adapter_now().pairable);
        // and it goes with the timer, with the first pairing, and with disable
        r.rt.start_pairing(5).await.unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await;
        settle().await;
        assert!(r.bt.st.lock().unwrap().gate.is_none(), "timeout");
        r.rt.start_pairing(60).await.unwrap();
        r.bt.pair("AA:BB:CC:DD:EE:01", "phone").unwrap();
        settle().await;
        assert!(r.bt.st.lock().unwrap().gate.is_none(), "first pairing");
        r.rt.start_pairing(60).await.unwrap();
        r.rt.disable().await.unwrap();
        assert!(r.bt.st.lock().unwrap().gate.is_none(), "disable");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_agent_opens_nothing_and_puts_everything_back() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.bt.st.lock().unwrap().refuse_agent = true;
        let e = r.rt.start_pairing(60).await.unwrap_err();
        assert!(e.to_string().contains("refused"), "{e}");
        let a = r.bt.adapter_now();
        assert!(!a.discoverable && !a.pairable);
        assert_eq!((a.discoverable_timeout, a.pairable_timeout), (180, 0));
        assert_eq!(state::load(r.dir.path()).restore_timeouts, None);
        assert_eq!(word(&r.rt.get_state().await), "ready");
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_the_stack_closed_by_its_own_timer_is_resynchronised_at_the_next_start(
    ) {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(30).await.unwrap();
        // the plugin dies; the stack's own timer later reports the adapter
        // closed (and the controller can stay visible: a property that reads
        // false is not proof)
        {
            let mut s = r.bt.st.lock().unwrap();
            s.gate = None;
            let a = s.adapter.as_mut().unwrap();
            a.discoverable = false;
            a.pairable = false;
            s.calls.clear();
        }
        let (bt, dir) = (r.bt, r.dir);
        let r2 = rig_over(bt.clone(), dir).await;
        r2.rt.reconcile_on_load().await;
        let calls = bt.calls();
        let on = calls.iter().position(|c| c == "discoverable=true");
        let off = calls.iter().rposition(|c| c == "discoverable=false");
        assert!(
            matches!((on, off), (Some(a), Some(b)) if a < b),
            "a real change of state, on then off, must clear it: {calls:?}"
        );
        assert!(!bt.adapter_now().discoverable);
        // a start with nothing to recover from does no such thing
        r2.rt.disable().await.unwrap();
        bt.st.lock().unwrap().calls.clear();
        r2.rt.enable().await.unwrap();
        assert!(
            !bt.calls().contains(&"discoverable=true".to_string()),
            "a clean start never makes the adapter visible, even for a moment"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_stacks_own_timer_is_a_backstop_that_fires_after_ours() {
        const { assert!(STACK_MARGIN > 0) };
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(30).await.unwrap();
        let a = r.bt.adapter_now();
        assert_eq!(
            (a.discoverable_timeout, a.pairable_timeout),
            (30 + STACK_MARGIN, 30 + STACK_MARGIN)
        );
        // our own timer closes the window at 30 s, before the stack's at 35 s
        tokio::time::sleep(Duration::from_secs(31)).await;
        settle().await;
        assert_eq!(word(&r.rt.get_state().await), "ready");
        assert!(r.bt.calls().iter().any(|c| c == "discoverable=false"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_that_fails_half_way_is_taken_down_again() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        // the agent goes in (and the stack makes the adapter pairable), then
        // the next step fails
        r.bt.st.lock().unwrap().refuse_discoverable = true;
        assert!(r.rt.start_pairing(60).await.is_err());
        {
            let s = r.bt.st.lock().unwrap();
            assert!(s.gate.is_none(), "the agent must not be left in");
            let a = s.adapter.as_ref().unwrap();
            assert!(!a.pairable && !a.discoverable, "nothing left open");
            assert_eq!((a.discoverable_timeout, a.pairable_timeout), (180, 0));
        }
        assert_eq!(state::load(r.dir.path()).restore_timeouts, None);
        assert_eq!(word(&r.rt.get_state().await), "ready");
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_pairing_trusts_the_device_and_a_pairing_outside_a_window_does_not(
    ) {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(60).await.unwrap();
        r.bt.pair("AA:BB:CC:DD:EE:01", "phone").unwrap();
        settle().await;
        assert_eq!(r.bt.st.lock().unwrap().trusted, ["AA:BB:CC:DD:EE:01"]);
        // something pairs a device with no window open (not through us)
        r.bt.add_paired("AA:BB:CC:DD:EE:02", "other");
        r.bt.send(Event::Paired("AA:BB:CC:DD:EE:02".into()));
        settle().await;
        assert_eq!(
            r.bt.st.lock().unwrap().trusted,
            ["AA:BB:CC:DD:EE:01"],
            "only devices paired inside our window are trusted"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_that_died_with_the_plugin_has_its_timeouts_put_back_at_the_next_start(
    ) {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(120).await.unwrap();
        assert_eq!(
            state::load(r.dir.path()).restore_timeouts,
            Some((180, 0)),
            "kept on disk while the window has them changed"
        );
        let a = r.bt.adapter_now();
        assert_eq!((a.discoverable_timeout, a.pairable_timeout), (125, 125));
        // the plugin dies: its connection goes, and with it its agent
        r.bt.st.lock().unwrap().gate = None;
        let (bt, dir) = (r.bt, r.dir);
        let r2 = rig_over(bt.clone(), dir).await;
        r2.rt.reconcile_on_load().await;
        let a = bt.adapter_now();
        assert_eq!(
            (a.discoverable_timeout, a.pairable_timeout),
            (180, 0),
            "the stack's own timeouts, not the window's"
        );
        assert!(!a.pairable && !a.discoverable);
        assert_eq!(state::load(r2.dir.path()).restore_timeouts, None);
    }

    #[tokio::test(start_paused = true)]
    async fn opening_the_window_again_restarts_it_and_keeps_the_original_timeouts(
    ) {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(30).await.unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        r.rt.start_pairing(60).await.unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(
            word(&r.rt.get_state().await),
            "pairing",
            "the first timer must not close the second window"
        );
        tokio::time::sleep(Duration::from_secs(41)).await;
        settle().await;
        assert_eq!(word(&r.rt.get_state().await), "ready");
        let a = r.bt.adapter_now();
        assert_eq!(
            (a.discoverable_timeout, a.pairable_timeout),
            (180, 0),
            "not (60, 60)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_from_an_earlier_window_cannot_close_a_later_one() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(120).await.unwrap(); // window 1
        r.rt.start_pairing(120).await.unwrap(); // window 2 replaces it
                                                // a timer that was already past its abort when window 2 opened
        r.rt.on_window_timeout(1).await;
        assert_eq!(word(&r.rt.get_state().await), "pairing");
        assert!(r.bt.adapter_now().pairable);
        r.rt.on_window_timeout(2).await;
        assert_eq!(word(&r.rt.get_state().await), "ready");
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_can_only_be_opened_on_a_running_receiver() {
        let r = rig().await;
        let e = r.rt.start_pairing(60).await.unwrap_err();
        assert!(e.to_string().contains("not running"), "{e}");
        assert!(r.bt.calls().is_empty());
        // degraded is not running either
        r.bt.st.lock().unwrap().refuse_register = true;
        r.rt.enable().await.unwrap();
        assert!(r.rt.start_pairing(60).await.is_err());
        assert!(!r.bt.adapter_now().pairable);
    }

    #[tokio::test(start_paused = true)]
    async fn the_window_length_is_bounded_and_payloads_are_never_echoed() {
        assert_eq!(parse_pairing(b"").unwrap(), WINDOW_DEFAULT);
        assert_eq!(parse_pairing(b"{}").unwrap(), WINDOW_DEFAULT);
        assert_eq!(parse_pairing(br#"{"v":1,"seconds":300}"#).unwrap(), 300);
        assert_eq!(parse_pairing(br#"{"seconds":1}"#).unwrap(), 1);
        for bad in [
            &br#"{"seconds":0}"#[..],
            br#"{"seconds":301}"#,
            br#"{"seconds":-5}"#,
            br#"{"v":2}"#,
            b"not json SECRET-TOKEN",
            br#"{"seconds":"SECRET-TOKEN"}"#,
        ] {
            let e = parse_pairing(bad).unwrap_err().to_string();
            assert!(!e.contains("SECRET-TOKEN"), "{e}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disabling_closes_the_window_withdraws_and_keeps_the_pairings() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.bt.add_paired("AA:BB:CC:DD:EE:01", "kept");
        r.rt.start_pairing(120).await.unwrap();
        let e = r.rt.disable().await.unwrap();
        assert_eq!(word(&e), "disabled");
        assert!(!e.enabled && e.pairing.is_none() && e.devices.is_empty());
        let s = r.bt.st.lock().unwrap();
        assert!(!s.endpoint && s.gate.is_none());
        let a = s.adapter.as_ref().unwrap();
        assert!(!a.discoverable && !a.pairable);
        assert_eq!(s.devices.len(), 1, "pairings are the stack's and are kept");
        assert!(!state::load(r.dir.path()).enabled);
    }

    #[tokio::test(start_paused = true)]
    async fn enabling_twice_changes_nothing() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        let calls = r.bt.calls().len();
        let e = r.rt.enable().await.unwrap();
        assert_eq!(word(&e), "ready");
        assert_eq!(r.bt.calls().len(), calls);
    }

    #[tokio::test(start_paused = true)]
    async fn the_switch_survives_a_restart_and_the_adapter_comes_up_closed() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(120).await.unwrap();
        // the plugin dies with the window open: nothing closes it
        let dir = r.dir;
        let bt = r.bt;
        assert!(bt.adapter_now().pairable);
        let r2 = rig_over(bt.clone(), dir).await;
        assert_eq!(
            word(&r2.rt.get_state().await),
            "disabled",
            "nothing before reconcile"
        );
        r2.rt.reconcile_on_load().await;
        let e = r2.rt.get_state().await;
        assert_eq!(word(&e), "ready");
        assert!(e.pairing.is_none());
        let a = bt.adapter_now();
        assert!(
            !a.discoverable && !a.pairable,
            "a restart never comes back open"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_disabled_receiver_stays_disabled_after_a_restart() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.disable().await.unwrap();
        let r2 = rig_over(r.bt.clone(), r.dir).await;
        r2.rt.reconcile_on_load().await;
        assert_eq!(word(&r2.rt.get_state().await), "disabled");
        assert_eq!(
            r2.conn.connects.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_connected_device_is_shown_and_the_state_follows_it() {
        let r = rig().await;
        r.bt.add_paired("AA:BB:CC:DD:EE:01", "phone");
        r.rt.enable().await.unwrap();
        let e = r.rt.get_state().await;
        assert_eq!(word(&e), "ready");
        assert_eq!(e.devices.len(), 1);
        r.bt.set_connected("AA:BB:CC:DD:EE:01", true);
        settle().await;
        let e = r.rt.get_state().await;
        assert_eq!(word(&e), "connected");
        assert!(e.devices[0].connected);
        r.bt.set_connected("AA:BB:CC:DD:EE:01", false);
        settle().await;
        assert_eq!(word(&r.rt.get_state().await), "ready");
        // an open window outranks "connected" in the word, and both are listed
        r.bt.set_connected("AA:BB:CC:DD:EE:01", true);
        settle().await;
        let e = r.rt.start_pairing(60).await.unwrap();
        assert_eq!(word(&e), "pairing");
        assert!(e.devices[0].connected);
    }

    #[tokio::test(start_paused = true)]
    async fn forgetting_a_device_removes_it_and_refuses_what_it_does_not_know()
    {
        let r = rig().await;
        r.bt.add_paired("AA:BB:CC:DD:EE:01", "phone");
        r.rt.enable().await.unwrap();
        let e = r.rt.forget_device("AA:BB:CC:DD:EE:01").await.unwrap();
        assert!(e.devices.is_empty());
        assert!(r
            .bt
            .calls()
            .contains(&"remove=AA:BB:CC:DD:EE:01".to_string()));
        let e = r.rt.forget_device("AA:BB:CC:DD:EE:99").await.unwrap_err();
        assert!(e.to_string().contains("no such device"), "{e}");
        assert_eq!(
            r.bt.st.lock().unwrap().remove_asked,
            ["AA:BB:CC:DD:EE:01"],
            "the stack is asked about the device we know, never about one we do not"
        );
        // while disabled there is nothing to forget through us
        r.rt.disable().await.unwrap();
        assert!(r.rt.forget_device("AA:BB:CC:DD:EE:01").await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn forget_payloads_are_checked_and_never_echoed() {
        assert_eq!(
            parse_forget(br#"{"v":1,"address":"aa:bb:cc:dd:ee:01"}"#).unwrap(),
            "AA:BB:CC:DD:EE:01"
        );
        for bad in [
            &b""[..],
            b"{}",
            br#"{"address":"../../etc/passwd SECRET-TOKEN"}"#,
            br#"{"address":"AA:BB:CC:DD:EE"}"#,
            br#"{"v":2,"address":"AA:BB:CC:DD:EE:01"}"#,
            b"SECRET-TOKEN",
        ] {
            let e = parse_forget(bad).unwrap_err().to_string();
            assert!(
                !e.contains("SECRET-TOKEN") && !e.contains("passwd"),
                "{e}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_stack_going_away_degrades_closes_the_gate_and_registers_again_when_it_is_back(
    ) {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(120).await.unwrap();
        let first = r.bt.clone();
        // the stack restarts: the old connection is dead, a new one is offered
        let second = FakeBluez::new(Some(adapter(true)));
        r.conn.set(Ok(second.clone()));
        first.send(Event::Gone);
        settle().await;
        let e = r.rt.get_state().await;
        assert_eq!(e.reason.as_deref(), Some(reason::UNAVAILABLE), "{e:?}");
        assert!(e.pairing.is_none(), "a window does not outlive the stack");
        let gate = first
            .st
            .lock()
            .unwrap()
            .gate
            .clone()
            .expect("registered once");
        assert!(
            !gate.is_open(),
            "the agent must refuse from the moment the stack is gone"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(word(&r.rt.get_state().await), "ready");
        assert!(second.st.lock().unwrap().endpoint);
        let a = second.adapter_now();
        assert!(!a.discoverable && !a.pairable);
    }

    #[tokio::test(start_paused = true)]
    async fn the_state_is_published_on_every_change() {
        let r = rig().await;
        assert_eq!(r.ann.announces.lock().unwrap().len(), 1);
        assert_eq!(
            r.ann.announces.lock().unwrap()[0].subject_type,
            SUBJECT_TYPE
        );
        r.rt.enable().await.unwrap();
        r.rt.start_pairing(60).await.unwrap();
        r.rt.stop_pairing().await.unwrap();
        r.rt.disable().await.unwrap();
        let words: Vec<String> = r
            .ann
            .updates
            .lock()
            .unwrap()
            .iter()
            .map(|u| u["state"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            words,
            ["ready", "pairing", "ready", "disabled"],
            "{words:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_verbs_answer_and_unknown_ones_are_refused() {
        let r = rig().await;
        let get = |v: &str| {
            let rt = r.rt.clone();
            let v = v.to_string();
            async move { rt.dispatch_verb(&v, b"").await }
        };
        let out = get("receiver.bluetooth.get_state").await.unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["v"], 1);
        assert_eq!(j["state"]["state"], "disabled");
        assert_eq!(j["state"]["enabled"], false);
        assert_eq!(j["state"]["adapter"]["present"], false);
        let out = get("receiver.bluetooth.enable").await.unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["state"]["state"], "ready");
        assert_eq!(j["state"]["adapter"]["address"], "D8:3A:DD:B8:D6:75");
        let out =
            r.rt.dispatch_verb(
                "receiver.bluetooth.start_pairing",
                br#"{"v":1,"seconds":45}"#,
            )
            .await
            .unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["state"]["state"], "pairing");
        assert!(j["state"]["pairing"]["until_ms"].as_u64().unwrap() > 0);
        assert!(matches!(
            r.rt.dispatch_verb("receiver.bluetooth.nope", b"").await,
            Err(VerbError::Unknown(_))
        ));
        // no verb ever puts a key in the state
        let text = String::from_utf8(out).unwrap().to_ascii_lowercase();
        assert!(!text.contains("key") && !text.contains("pin"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn every_listed_verb_is_dispatched() {
        let r = rig().await;
        r.rt.enable().await.unwrap();
        for verb in VERBS {
            let payload: &[u8] = match verb {
                "receiver.bluetooth.forget_device" => {
                    br#"{"address":"AA:BB:CC:DD:EE:01"}"#
                }
                _ => b"",
            };
            if let Err(VerbError::Unknown(_)) =
                r.rt.dispatch_verb(verb, payload).await
            {
                panic!("{verb} is listed but not dispatched");
            }
        }
    }

    // ----- streaming: real time, because a real writer thread runs -----

    const TPATH: &str = "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd1";
    const PHONE: &str = "E0:8F:4C:9E:A7:72";

    fn fast() -> RuntimeConfig {
        RuntimeConfig {
            retry_every: Duration::from_millis(100),
            watch_every: Duration::from_millis(40),
            stream_retry_every: Duration::from_millis(100),
            park_grace: Duration::from_millis(600),
        }
    }

    async fn stream_rig_with(
        pcm: (crate::sink::fake::FakePcm, Arc<std::sync::Mutex<Vec<i16>>>),
    ) -> (Rig, crate::bluez::fake::Link) {
        stream_rig_cfg(fast(), pcm).await
    }

    async fn stream_rig_cfg(
        cfg: RuntimeConfig,
        pcm: (crate::sink::fake::FakePcm, Arc<std::sync::Mutex<Vec<i16>>>),
    ) -> (Rig, crate::bluez::fake::Link) {
        let bt = FakeBluez::new(Some(adapter(true)));
        bt.add_paired(PHONE, "Test phone");
        let r = rig_with(bt, tempfile::tempdir().unwrap(), cfg, pcm).await;
        r.rt.enable().await.unwrap();
        let link = r.bt.add_transport(TPATH);
        (r, link)
    }

    async fn stream_rig() -> (Rig, crate::bluez::fake::Link) {
        stream_rig_with(crate::sink::fake::FakePcm::new()).await
    }

    async fn word_is(r: &Rig, want: &str) {
        for _ in 0..500 {
            if r.rt.get_state().await.state == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never reached {want}: {:?}", r.rt.get_state().await);
    }

    async fn play_vector(link: &crate::bluez::fake::Link) -> Vec<i16> {
        let (frames, expected) =
            crate::testdata::vector(crate::testdata::XQ_44K);
        for pk in
            crate::testdata::packets(&crate::testdata::split(&frames), 3, 100)
        {
            link.send(pk);
        }
        expected
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_starts_streaming_is_played_through_and_ends_cleanly()
    {
        let (r, link) = stream_rig().await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let e = r.rt.get_state().await;
        let streaming = e.streaming.expect("streaming is shown");
        assert_eq!(
            streaming.device,
            DeviceBrief {
                address: PHONE.into(),
                name: "Test phone".into()
            }
        );
        assert!(streaming.since_ms > 0);
        assert!(e.blocked.is_none());
        assert_eq!(
            r.player.calls()[0],
            crate::player::fake::Call::Play(crate::player::Tags::for_device(
                "Test phone"
            ))
        );
        let expected = play_vector(&link).await;
        link.hang_up();
        word_is(&r, "ready").await;
        assert_eq!(
            *r.written.lock().unwrap(),
            expected,
            "all of it, exactly as decoded"
        );
        assert_eq!(r.bt.st.lock().unwrap().released, [TPATH]);
        assert_eq!(
            r.player.calls().last(),
            Some(&crate::player::fake::Call::End)
        );
        assert!(r.rt.get_state().await.streaming.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_source_waits_and_the_first_is_undisturbed() {
        let (r, _link) = stream_rig().await;
        r.bt.add_paired("AA:BB:CC:DD:EE:02", "Second");
        let second = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02/fd2";
        let _l2 = r.bt.add_transport(second);
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        r.bt.transport_is(second, TransportState::Pending);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            r.bt.st.lock().unwrap().acquired,
            [TPATH],
            "the second is left unacquired"
        );
        let e = r.rt.get_state().await;
        assert_eq!(e.streaming.unwrap().device.address, PHONE);
        assert_eq!(
            r.player
                .count(|c| matches!(c, crate::player::fake::Call::Play(_))),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_is_refused_is_shown_blocked_and_played_when_it_can_be(
    ) {
        let (r, _link) = stream_rig().await;
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Busy);
        r.bt.transport_is(TPATH, TransportState::Pending);
        for _ in 0..300 {
            if r.rt.get_state().await.blocked.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let e = r.rt.get_state().await;
        assert_eq!(e.blocked.as_deref(), Some("capture_busy"));
        assert_ne!(e.state, "streaming");
        assert!(
            r.bt.st.lock().unwrap().acquired.is_empty(),
            "left unacquired"
        );
        // the other capture ends; the source is still waiting
        *r.player.play_error.lock().unwrap() = None;
        word_is(&r, "streaming").await;
        let e = r.rt.get_state().await;
        assert!(e.blocked.is_none());
        assert_eq!(r.bt.st.lock().unwrap().acquired, [TPATH]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_gives_up_waiting_clears_the_block_and_is_not_tried_again(
    ) {
        let (r, _link) = stream_rig().await;
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Busy);
        r.bt.transport_is(TPATH, TransportState::Pending);
        for _ in 0..300 {
            if r.rt.get_state().await.blocked.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.bt.transport_is(TPATH, TransportState::Idle);
        for _ in 0..300 {
            if r.rt.get_state().await.blocked.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(r.rt.get_state().await.blocked.is_none());
        *r.player.play_error.lock().unwrap() = None;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_ne!(
            r.rt.get_state().await.state,
            "streaming",
            "nothing is taken that stopped asking"
        );
        assert!(r.bt.st.lock().unwrap().acquired.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_is_refused_twice_is_still_tried_a_third_time() {
        let (r, _link) = stream_rig().await;
        let busy = || Some(crate::player::PlayerError::Busy);
        r.player
            .play_script
            .lock()
            .unwrap()
            .extend([busy(), busy(), None]);
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        assert_eq!(
            r.player
                .count(|c| matches!(c, crate::player::fake::Call::Play(_))),
            3
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_source_that_signals_again_is_not_asked_about_again_before_its_turn(
    ) {
        let slow = RuntimeConfig {
            retry_every: Duration::from_secs(30),
            watch_every: Duration::from_millis(40),
            stream_retry_every: Duration::from_secs(30),
            park_grace: Duration::from_millis(600),
        };
        let (r, _link) =
            stream_rig_cfg(slow, crate::sink::fake::FakePcm::new()).await;
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Busy);
        r.bt.transport_is(TPATH, TransportState::Pending);
        for _ in 0..300 {
            if r.rt.get_state().await.blocked.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.bt.transport_is(TPATH, TransportState::Active);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            r.player
                .count(|c| matches!(c, crate::player::fake::Call::Play(_))),
            1,
            "one ask; the next is the timer's"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_device_going_idle_does_not_end_the_stream_in_progress() {
        let (r, _link) = stream_rig().await;
        r.bt.add_paired("AA:BB:CC:DD:EE:02", "Second");
        let second = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02/fd2";
        let _l2 = r.bt.add_transport(second);
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        r.bt.transport_is(second, TransportState::Idle);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(r.rt.get_state().await.state, "streaming");
        assert!(r.bt.st.lock().unwrap().released.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_note_from_an_earlier_stream_ends_nothing() {
        let (r, _link) = stream_rig().await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let first =
            r.rt.inner.lock().await.stream.as_ref().unwrap().stream.id();
        // nothing is streaming after this ...
        r.bt.transport_is(TPATH, TransportState::Idle);
        word_is(&r, "ready").await;
        // ... so a stale note about a device failure changes nothing
        r.rt.notes_tx
            .send(Note {
                id: first,
                end: End::DeviceFailed("late".into()),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(r.rt.get_state().await.blocked.is_none());
        // and a second stream is not ended by the first one's late note
        let _link2 = r.bt.add_transport(TPATH);
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let second =
            r.rt.inner.lock().await.stream.as_ref().unwrap().stream.id();
        assert_ne!(second, first, "every stream has a number of its own");
        r.rt.notes_tx
            .send(Note {
                id: first,
                end: End::PlayerEnded,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(r.rt.get_state().await.state, "streaming");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rate_the_sink_does_not_serve_ends_the_stream_and_says_so() {
        let (r, link) = stream_rig().await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let (frames, _) = crate::testdata::vector(crate::testdata::RATE_32K);
        link.send(
            crate::testdata::packets(&crate::testdata::split(&frames), 4, 0)
                .remove(0),
        );
        word_is(&r, "ready").await;
        assert_eq!(
            r.rt.get_state().await.blocked.as_deref(),
            Some("unsupported_rate")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_operator_stop_is_prompt_even_when_the_device_has_no_room() {
        let (mut pcm, written) = crate::sink::fake::FakePcm::new();
        pcm.full_every = 1;
        let (r, link) = stream_rig_with((pcm, written)).await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let _ = play_vector(&link).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t = std::time::Instant::now();
        *r.player.tags_error.lock().unwrap() =
            Some(crate::player::PlayerError::Absent);
        word_is(&r, "ready").await;
        assert!(
            t.elapsed() < Duration::from_millis(1_200),
            "nothing is held back for an operator's stop: {:?}",
            t.elapsed()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_the_stack_has_not_listed_is_shown_by_its_address() {
        let (r, _link) = stream_rig().await;
        let stranger = "/org/bluez/hci0/dev_11_22_33_44_55_66/fd3";
        let _l = r.bt.add_transport(stranger);
        r.bt.transport_is(stranger, TransportState::Pending);
        word_is(&r, "streaming").await;
        let d = r.rt.get_state().await.streaming.unwrap().device;
        assert_eq!(d.name, d.address);
        assert_eq!(d.address, "11:22:33:44:55:66");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_block_does_not_outlive_the_stack_it_was_shown_for() {
        let (r, _link) = stream_rig().await;
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Busy);
        r.bt.transport_is(TPATH, TransportState::Pending);
        for _ in 0..300 {
            if r.rt.get_state().await.blocked.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.bt.send(Event::Gone);
        word_is(&r, "degraded").await;
        *r.player.play_error.lock().unwrap() = None;
        word_is(&r, "ready").await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let e = r.rt.get_state().await;
        assert!(e.blocked.is_none(), "{e:?}");
        assert_eq!(e.state, "ready", "and the old source is not taken");
    }

    const TPATH2: &str = "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd2";

    async fn stopped_by_the_operator() -> (Rig, crate::bluez::fake::Link) {
        let (r, link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        *r.player.tags_error.lock().unwrap() =
            Some(crate::player::PlayerError::Absent);
        word_is(&r, "connected").await;
        *r.player.tags_error.lock().unwrap() = None;
        (r, link)
    }

    fn plays(r: &Rig) -> usize {
        r.player
            .count(|c| matches!(c, crate::player::fake::Call::Play(_)))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_operators_stop_holds_against_the_source_asking_again_until_it_gives_up(
    ) {
        let (r, _link) = stopped_by_the_operator().await;
        assert_eq!(plays(&r), 1);
        // the source's stack sets the stream up again at once and asks
        let _l2 = r.bt.add_transport(TPATH2);
        r.bt.transport_is(TPATH2, TransportState::Idle);
        r.bt.transport_is(TPATH2, TransportState::Pending);
        r.bt.transport_is(TPATH2, TransportState::Active);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(plays(&r), 1, "the stop is held: the player is not asked");
        assert_eq!(r.rt.get_state().await.state, "connected");
        assert!(
            r.rt.get_state().await.blocked.is_none(),
            "and it is no fault"
        );
        // it has asked, so it stays held after the grace too, however often
        tokio::time::sleep(Duration::from_millis(500)).await;
        r.bt.transport_is(TPATH2, TransportState::Active);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(plays(&r), 1, "still held once the grace has passed");
        // it gives up; a later play of its own is a new play
        r.bt.transport_is(TPATH2, TransportState::Idle);
        r.bt.transport_is(TPATH2, TransportState::Pending);
        word_is(&r, "streaming").await;
        assert_eq!(plays(&r), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_play_after_the_grace_is_a_new_play_and_not_held() {
        let (r, _link) = stopped_by_the_operator().await;
        tokio::time::sleep(Duration::from_millis(900)).await;
        let _l2 = r.bt.add_transport(TPATH2);
        r.bt.transport_is(TPATH2, TransportState::Idle);
        r.bt.transport_is(TPATH2, TransportState::Pending);
        word_is(&r, "streaming").await;
        assert_eq!(plays(&r), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_source_that_goes_away_is_not_waited_for() {
        let (r, _link) = stopped_by_the_operator().await;
        r.bt.set_connected(PHONE, false);
        for _ in 0..300 {
            if !r.rt.get_state().await.devices[0].connected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.bt.set_connected(PHONE, true);
        let _l2 = r.bt.add_transport(TPATH2);
        r.bt.transport_is(TPATH2, TransportState::Pending);
        word_is(&r, "streaming").await;
        assert_eq!(plays(&r), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_device_is_not_held_by_a_stop_of_the_first() {
        let (r, _link) = stopped_by_the_operator().await;
        r.bt.add_paired("AA:BB:CC:DD:EE:02", "Second");
        let second = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02/fd1";
        let _l2 = r.bt.add_transport(second);
        r.bt.transport_is(second, TransportState::Pending);
        word_is(&r, "streaming").await;
        assert_eq!(
            r.rt.get_state().await.streaming.unwrap().device.address,
            "AA:BB:CC:DD:EE:02"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_source_going_idle_ends_the_stream_and_what_is_held_plays_out()
    {
        let (r, link) = stream_rig().await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let expected = play_vector(&link).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        r.bt.transport_is(TPATH, TransportState::Idle);
        word_is(&r, "ready").await;
        assert_eq!(*r.written.lock().unwrap(), expected);
        assert_eq!(r.bt.st.lock().unwrap().released, [TPATH]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_operator_stopping_the_capture_ends_the_stream_and_gives_it_back(
    ) {
        let (r, _link) = stream_rig().await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        *r.player.tags_error.lock().unwrap() =
            Some(crate::player::PlayerError::Absent);
        word_is(&r, "ready").await;
        assert_eq!(
            r.bt.st.lock().unwrap().released,
            [TPATH],
            "the source is told to stop"
        );
        assert!(
            r.rt.get_state().await.blocked.is_none(),
            "an operator's stop is not a fault"
        );
        assert_eq!(
            r.player.calls().last(),
            Some(&crate::player::fake::Call::End)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disabling_during_a_stream_ends_it_before_anything_is_withdrawn() {
        let (r, _link) = stream_rig().await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let e = r.rt.disable().await.unwrap();
        assert_eq!(e.state, "disabled");
        assert!(e.streaming.is_none() && e.blocked.is_none());
        assert_eq!(r.bt.st.lock().unwrap().released, [TPATH]);
        assert_eq!(
            r.player.calls().last(),
            Some(&crate::player::fake::Call::End)
        );
        assert!(!r.bt.st.lock().unwrap().endpoint);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_stack_going_away_mid_stream_ends_it_and_the_player_is_still_told(
    ) {
        let (r, _link) = stream_rig().await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        r.bt.send(Event::Gone);
        word_is(&r, "degraded").await;
        assert!(r.rt.get_state().await.streaming.is_none());
        assert_eq!(
            r.player.calls().last(),
            Some(&crate::player::fake::Call::End),
            "no capture is left playing silence"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_transport_event_on_a_sink_that_is_not_running_does_nothing() {
        let (r, _link) = stream_rig().await;
        r.rt.disable().await.unwrap();
        r.bt.transport_is(TPATH, TransportState::Pending);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(r.player.calls().is_empty());
        assert!(r.bt.st.lock().unwrap().acquired.is_empty());
        assert_eq!(r.rt.get_state().await.state, "disabled");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_open_window_outranks_a_stream_in_the_word_and_both_are_shown() {
        let (r, _link) = stream_rig().await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let e = r.rt.start_pairing(30).await.unwrap();
        assert_eq!(e.state, "pairing");
        assert!(e.streaming.is_some() && e.pairing.is_some());
        let e = r.rt.stop_pairing().await.unwrap();
        assert_eq!(e.state, "streaming");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_that_fails_under_the_stream_ends_it_and_says_so() {
        let (mut pcm, written) = crate::sink::fake::FakePcm::new();
        pcm.fail_after = Some(1);
        let (r, link) = stream_rig_with((pcm, written)).await;
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        // enough audio to pass the prebuffer, so the writer writes
        let (frames, _) = crate::testdata::vector(crate::testdata::REAL_48K);
        for pk in
            crate::testdata::packets(&crate::testdata::split(&frames), 8, 0)
        {
            link.send(pk);
        }
        for _ in 0..300 {
            if r.rt.get_state().await.blocked.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let e = r.rt.get_state().await;
        assert_eq!(e.blocked.as_deref(), Some("loopback_unavailable"));
        assert!(e.streaming.is_none());
        assert_eq!(
            r.player.calls().last(),
            Some(&crate::player::fake::Call::End)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_published_state_carries_the_stream_and_the_block_when_there_are_any(
    ) {
        let (r, _link) = stream_rig().await;
        let j = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert!(j.get("streaming").is_none() && j.get("blocked").is_none());
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let j = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert_eq!(j["state"], "streaming");
        assert_eq!(j["streaming"]["device"]["name"], "Test phone");
        assert_eq!(j["streaming"]["device"]["address"], PHONE);
        let updates = r
            .ann
            .updates
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u["state"] == "streaming")
            .count();
        assert!(updates >= 1, "the subject was told");
    }

    // ----- the phone's own controls (AVRCP) -----

    use crate::bluez::{PlayStatus, PlayerInfo, RemoteInfo, TrackInfo};
    use crate::player::fake::Call;

    fn track(title: &str, artist: &str, album: &str) -> TrackInfo {
        TrackInfo {
            title: Some(title.into()),
            artist: Some(artist.into()),
            album: Some(album.into()),
            duration_ms: Some(224_173),
            track_number: Some(3),
            track_count: Some(12),
        }
    }

    fn remote(
        volume: Option<u16>,
        status: PlayStatus,
        t: TrackInfo,
    ) -> RemoteInfo {
        RemoteInfo {
            volume,
            player: Some(PlayerInfo {
                status,
                track: t,
                position_ms: Some(1500),
                browsable: false,
            }),
        }
    }

    /// Wait until `ok` holds of what the fake player was told.
    async fn player_told(r: &Rig, ok: impl Fn(&[Call]) -> bool) {
        for _ in 0..500 {
            if ok(&r.player.calls()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the player was never told: {:?}", r.player.calls());
    }

    fn volumes(r: &Rig) -> Vec<u8> {
        r.player
            .calls()
            .iter()
            .filter_map(|c| match c {
                Call::Volume(v) => Some(*v),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_stacks_scale_of_127_is_a_percentage() {
        assert_eq!(percent_of(0), 0);
        assert_eq!(percent_of(127), 100);
        assert_eq!(percent_of(63), 50);
        assert_eq!(percent_of(25), 20);
        assert_eq!(percent_of(102), 80);
        assert_eq!(percent_of(1000), 100, "past the scale is the top");
        let mut last = 0;
        for raw in 0..=127u16 {
            let p = percent_of(raw);
            assert!(p >= last && p <= 100, "{raw} -> {p}");
            last = p;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connected_phones_player_and_volume_are_shown() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        let none = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert!(none.get("remote").is_none(), "nothing yet: {none}");
        r.bt.set_connected(PHONE, true);
        settle().await;
        let still = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert!(
            still.get("remote").is_none(),
            "a phone that says nothing shows nothing: {still}"
        );
        r.bt.set_remote(
            PHONE,
            remote(
                Some(100),
                PlayStatus::Playing,
                track("Weathervane", "Hunter Metts", "Weathervane"),
            ),
        );
        settle().await;
        let j = serde_json::to_value(r.rt.get_state().await).unwrap();
        let rem = &j["remote"];
        assert_eq!(rem["device"]["address"], PHONE);
        assert_eq!(rem["device"]["name"], "Test phone");
        assert_eq!(rem["volume_percent"], 79);
        assert_eq!(rem["player"]["status"], "playing");
        assert_eq!(rem["player"]["position_ms"], 1500);
        let t = &rem["player"]["track"];
        assert_eq!(t["title"], "Weathervane");
        assert_eq!(t["artist"], "Hunter Metts");
        assert_eq!(t["album"], "Weathervane");
        assert_eq!(t["duration_ms"], 224_173);
        assert_eq!(t["track_number"], 3);
        assert_eq!(t["track_count"], 12);
        let published = r.ann.updates.lock().unwrap().last().cloned().unwrap();
        assert_eq!(published["remote"]["player"]["status"], "playing");
        r.bt.set_connected(PHONE, false);
        settle().await;
        let gone = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert!(gone.get("remote").is_none(), "{gone}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_phone_that_names_no_track_shows_its_status_alone() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(None, PlayStatus::Paused, TrackInfo::default()),
        );
        settle().await;
        let j = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert_eq!(j["remote"]["player"]["status"], "paused");
        assert!(j["remote"]["player"].get("track").is_none(), "{j}");
        assert!(j["remote"].get("volume_percent").is_none(), "{j}");
    }

    #[tokio::test(start_paused = true)]
    async fn disabling_forgets_what_the_phone_said() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(50), PlayStatus::Playing, track("a", "b", "c")),
        );
        settle().await;
        assert!(r.rt.get_state().await.remote.is_some());
        r.rt.disable().await.unwrap();
        assert!(r.rt.get_state().await.remote.is_none());
        r.rt.enable().await.unwrap();
        assert!(r.rt.get_state().await.remote.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_track_the_phone_names_is_what_the_capture_shows() {
        let (r, _link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Playing, track("One", "Band", "LP")),
        );
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let want = |t: &str, a: &str, al: &str| {
            let (t, a, al) = (t.to_string(), a.to_string(), al.to_string());
            move |calls: &[Call]| {
                calls.iter().any(|c| {
                    matches!(c,
                    Call::Tags(x) if x.title.as_deref() == Some(&t)
                        && x.artist.as_deref() == Some(&a)
                        && x.album.as_deref() == Some(&al))
                })
            }
        };
        player_told(&r, want("One", "Band", "LP")).await;
        // the next track
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Playing, track("Two", "Duo", "EP")),
        );
        player_told(&r, want("Two", "Duo", "EP")).await;
        // a phone that stops naming a title is the device again
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Stopped, TrackInfo::default()),
        );
        player_told(&r, |calls| {
            calls.iter().rev().take(3).any(|c| {
                matches!(c, Call::Tags(x)
                    if *x == crate::player::Tags::for_device("Test phone"))
            })
        })
        .await;
        // the title only: no artist or album the phone did not give
        r.bt.set_remote(
            PHONE,
            remote(
                Some(127),
                PlayStatus::Playing,
                TrackInfo {
                    title: Some("Solo".into()),
                    ..TrackInfo::default()
                },
            ),
        );
        player_told(&r, |calls| {
            calls.iter().rev().take(3).any(|c| {
                matches!(c, Call::Tags(x) if x.title.as_deref() == Some("Solo")
                    && x.artist.is_none() && x.album.is_none())
            })
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_of_the_phones_volume_moves_the_players() {
        let (r, _link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Playing, track("A", "B", "C")),
        );
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            volumes(&r).is_empty(),
            "the volume a stream starts with is not a change: {:?}",
            r.player.calls()
        );
        r.bt.set_remote(
            PHONE,
            remote(Some(63), PlayStatus::Playing, track("A", "B", "C")),
        );
        player_told(&r, |c| c.contains(&Call::Volume(50))).await;
        // the same volume again, and a change of track, move nothing
        r.bt.set_remote(
            PHONE,
            remote(Some(63), PlayStatus::Playing, track("D", "E", "F")),
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(volumes(&r), [50]);
        r.bt.set_remote(
            PHONE,
            remote(Some(0), PlayStatus::Playing, track("D", "E", "F")),
        );
        player_told(&r, |c| c.contains(&Call::Volume(0))).await;
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Playing, track("D", "E", "F")),
        );
        player_told(&r, |c| c.contains(&Call::Volume(100))).await;
        assert_eq!(volumes(&r), [50, 0, 100]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_volume_the_phone_sets_while_nothing_of_its_is_playing_moves_nothing(
    ) {
        let (r, _link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Paused, track("A", "B", "C")),
        );
        settle().await;
        r.bt.set_remote(
            PHONE,
            remote(Some(30), PlayStatus::Paused, track("A", "B", "C")),
        );
        settle().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(volumes(&r).is_empty(), "{:?}", r.player.calls());
        // and a stream that starts later has the volume it finds as its own
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(volumes(&r).is_empty(), "{:?}", r.player.calls());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_that_ends_moves_nothing_until_the_next_one_has_started() {
        let (r, link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Playing, track("A", "B", "C")),
        );
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        r.bt.set_remote(
            PHONE,
            remote(Some(63), PlayStatus::Playing, track("A", "B", "C")),
        );
        player_told(&r, |c| c.contains(&Call::Volume(50))).await;
        link.hang_up();
        word_is(&r, "connected").await;
        r.bt.set_remote(
            PHONE,
            remote(Some(20), PlayStatus::Paused, track("A", "B", "C")),
        );
        settle().await;
        assert_eq!(volumes(&r), [50], "nothing moved while it was not playing");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_phones_state_follows_it_while_streaming_and_is_published() {
        let (r, _link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Playing, track("A", "B", "C")),
        );
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        let j = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert_eq!(j["state"], "streaming");
        assert_eq!(j["remote"]["player"]["track"]["title"], "A");
        assert_eq!(j["remote"]["volume_percent"], 100);
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Paused, track("A", "B", "C")),
        );
        for _ in 0..200 {
            let j = serde_json::to_value(r.rt.get_state().await).unwrap();
            if j["remote"]["player"]["status"] == "paused" {
                let last = r.ann.updates.lock().unwrap().last().cloned();
                assert_eq!(
                    last.unwrap()["remote"]["player"]["status"],
                    "paused",
                    "the subject was told"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the paused status never showed");
    }

    #[tokio::test(start_paused = true)]
    async fn control_sends_each_command_to_the_phones_player() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(50), PlayStatus::Paused, track("A", "B", "C")),
        );
        settle().await;
        for (word, want) in [
            ("play", PlayerCommand::Play),
            ("pause", PlayerCommand::Pause),
            ("stop", PlayerCommand::Stop),
            ("next", PlayerCommand::Next),
            ("previous", PlayerCommand::Previous),
        ] {
            let body = format!(r#"{{"v":1,"action":"{word}"}}"#);
            let out = r
                .rt
                .dispatch_verb("receiver.bluetooth.control", body.as_bytes())
                .await
                .unwrap();
            let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(j["v"], 1);
            assert_eq!(j["state"]["remote"]["device"]["address"], PHONE);
            assert_eq!(
                r.bt.commands().last(),
                Some(&(PHONE.to_string(), want))
            );
        }
        assert_eq!(r.bt.commands().len(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn control_is_refused_with_nobody_to_send_to_and_nothing_is_sent() {
        let r = rig().await;
        let say = |body: &'static str| {
            let rt = r.rt.clone();
            async move {
                rt.dispatch_verb("receiver.bluetooth.control", body.as_bytes())
                    .await
            }
        };
        // not running
        assert!(matches!(
            say(r#"{"v":1,"action":"play"}"#).await,
            Err(VerbError::Invalid(_))
        ));
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        // not connected
        assert!(matches!(
            say(r#"{"v":1,"action":"play"}"#).await,
            Err(VerbError::Invalid(_))
        ));
        // connected, with no player
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            RemoteInfo {
                volume: Some(40),
                player: None,
            },
        );
        settle().await;
        assert!(matches!(
            say(r#"{"v":1,"action":"play"}"#).await,
            Err(VerbError::Invalid(_))
        ));
        assert!(r.bt.commands().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn control_payloads_are_checked_and_never_echoed() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(50), PlayStatus::Paused, track("A", "B", "C")),
        );
        settle().await;
        for bad in [
            &br#"{"v":1,"action":"rm -rf SECRETWORD"}"#[..],
            br#"{"v":1}"#,
            br#"{"v":2,"action":"play"}"#,
            br#"{"v":1,"action":"PLAY"}"#,
            b"not json SECRETWORD",
            b"",
        ] {
            match r.rt.dispatch_verb("receiver.bluetooth.control", bad).await {
                Err(VerbError::Invalid(text)) => {
                    assert!(!text.contains("SECRETWORD"), "{text}")
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
        assert!(r.bt.commands().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_phone_that_does_not_take_the_command_is_a_retry_not_a_refusal() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(50), PlayStatus::Playing, track("A", "B", "C")),
        );
        settle().await;
        r.bt.st.lock().unwrap().refuse_control =
            Some(BtError::Refused("NotSupported".into()));
        match r
            .rt
            .dispatch_verb(
                "receiver.bluetooth.control",
                br#"{"v":1,"action":"next"}"#,
            )
            .await
        {
            Err(VerbError::Remote(text)) => {
                assert!(text.contains("did not take the command"), "{text}")
            }
            other => panic!("expected a retryable failure, got {other:?}"),
        }
    }

    // ----- seek, the phone's volume, the phone's library, the progress the player shows -----

    fn browsable_remote(volume: Option<u16>) -> RemoteInfo {
        let mut r = remote(volume, PlayStatus::Playing, track("A", "B", "C"));
        if let Some(p) = r.player.as_mut() {
            p.browsable = true;
        }
        r
    }

    fn item(
        path: &str,
        name: &str,
        kind: ItemKind,
        playable: bool,
    ) -> crate::bluez::BrowseItem {
        crate::bluez::BrowseItem {
            path: path.into(),
            name: name.into(),
            kind,
            playable,
        }
    }

    const P0: &str = "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/player0";

    fn root_listing() -> Listing {
        Listing {
            folder: Some("Library".into()),
            items: vec![
                item(
                    &format!("{P0}/Filesystem"),
                    "Files",
                    ItemKind::Folder,
                    false,
                ),
                item(
                    &format!("{P0}/Filesystem/i1"),
                    "Song",
                    ItemKind::Audio,
                    true,
                ),
                item(
                    &format!("{P0}/Filesystem/i2"),
                    "Clip",
                    ItemKind::Video,
                    false,
                ),
            ],
        }
    }

    #[test]
    fn the_phones_volume_scale_round_trips_through_the_players() {
        assert_eq!(raw_of(0), 0);
        assert_eq!(raw_of(100), 127);
        assert_eq!(raw_of(50), 64);
        assert_eq!(raw_of(250), 127, "past 100 is the top");
        for p in 0..=100u8 {
            assert_eq!(
                percent_of(raw_of(p)),
                p,
                "{p}% survives the round trip"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_keys_of_a_seek_are_a_start_and_a_release_and_a_position_goes_to_the_seek_verb(
    ) {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(50), PlayStatus::Playing, track("A", "B", "C")),
        );
        settle().await;
        for (word, want) in [
            ("fast_forward", PlayerCommand::FastForward),
            ("release", PlayerCommand::Release),
            ("rewind", PlayerCommand::Rewind),
            ("release", PlayerCommand::Release),
        ] {
            let body = format!(r#"{{"v":1,"action":"{word}"}}"#);
            r.rt.dispatch_verb("receiver.bluetooth.control", body.as_bytes())
                .await
                .unwrap();
            assert_eq!(
                r.bt.commands().last(),
                Some(&(PHONE.to_string(), want))
            );
        }
        assert_eq!(r.bt.commands().len(), 4);
        // `control` names a key, never a position: a position is the seek
        // verb's, and that one holds a key and lets go of it
        for bad in [
            &br#"{"v":1,"action":"seek"}"#[..],
            br#"{"v":1,"action":"seek_to","position_ms":5000}"#,
            br#"{"v":1,"action":"position"}"#,
            br#"{"v":1,"action":"fast-forward"}"#,
        ] {
            assert!(matches!(
                r.rt.dispatch_verb("receiver.bluetooth.control", bad).await,
                Err(VerbError::Invalid(_))
            ));
        }
        assert_eq!(r.bt.commands().len(), 4);
        r.rt.dispatch_verb(
            "receiver.bluetooth.seek",
            br#"{"v":1,"position_ms":60000}"#,
        )
        .await
        .unwrap();
        assert_eq!(
            r.bt.commands().last(),
            Some(&(PHONE.to_string(), PlayerCommand::FastForward))
        );
    }

    // ----- a position: hold a key until the phone reports it, then let go -----

    fn at(position_ms: u32) -> RemoteInfo {
        let mut info =
            remote(Some(50), PlayStatus::Playing, track("A", "B", "C"));
        info.player.as_mut().unwrap().position_ms = Some(position_ms);
        info
    }

    async fn seek_rig(position_ms: u32) -> Rig {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(PHONE, at(position_ms));
        settle().await;
        r
    }

    async fn seek_to(r: &Rig, position_ms: u32) -> Result<Vec<u8>, VerbError> {
        let body = format!(r#"{{"v":1,"position_ms":{position_ms}}}"#);
        r.rt.dispatch_verb("receiver.bluetooth.seek", body.as_bytes())
            .await
    }

    fn keys(r: &Rig) -> Vec<PlayerCommand> {
        r.bt.commands().into_iter().map(|c| c.1).collect()
    }

    /// The phone reports `position_ms`; the seek looks a few times.
    async fn phone_is_at(r: &Rig, position_ms: u32) {
        r.bt.set_remote(PHONE, at(position_ms));
        tokio::time::sleep(Duration::from_millis(600)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_position_ahead_holds_a_fast_forward_until_the_phone_reports_it_then_lets_go(
    ) {
        let r = seek_rig(1_500).await;
        seek_to(&r, 60_000).await.unwrap();
        assert_eq!(keys(&r), [PlayerCommand::FastForward]);
        phone_is_at(&r, 30_000).await;
        phone_is_at(&r, 59_000).await;
        assert_eq!(
            keys(&r),
            [PlayerCommand::FastForward],
            "short of the position the key stays down"
        );
        phone_is_at(&r, 60_400).await;
        assert_eq!(
            keys(&r),
            [PlayerCommand::FastForward, PlayerCommand::Release]
        );
        // and it is over: nothing more is sent
        phone_is_at(&r, 70_000).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(keys(&r).len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_position_behind_holds_a_rewind_and_lets_go_at_the_position_or_past_it(
    ) {
        let r = seek_rig(100_000).await;
        seek_to(&r, 40_000).await.unwrap();
        assert_eq!(keys(&r), [PlayerCommand::Rewind]);
        phone_is_at(&r, 60_000).await;
        assert_eq!(keys(&r), [PlayerCommand::Rewind]);
        phone_is_at(&r, 38_000).await;
        assert_eq!(keys(&r), [PlayerCommand::Rewind, PlayerCommand::Release]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_position_the_phone_is_already_at_holds_nothing() {
        let r = seek_rig(30_000).await;
        seek_to(&r, 30_000).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(keys(&r).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_seek_lets_go_of_the_one_in_progress_before_it_starts_another(
    ) {
        let r = seek_rig(1_500).await;
        seek_to(&r, 120_000).await.unwrap();
        phone_is_at(&r, 30_000).await;
        seek_to(&r, 5_000).await.unwrap();
        assert_eq!(
            keys(&r),
            [
                PlayerCommand::FastForward,
                PlayerCommand::Release,
                PlayerCommand::Rewind
            ],
            "the forward seek is let go of before the rewind starts"
        );
        // the first seek's position is reached now: it has been taken over
        // and says nothing
        phone_is_at(&r, 130_000).await;
        assert_eq!(keys(&r).len(), 3);
        phone_is_at(&r, 4_000).await;
        assert_eq!(
            keys(&r),
            [
                PlayerCommand::FastForward,
                PlayerCommand::Release,
                PlayerCommand::Rewind,
                PlayerCommand::Release
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_hold_that_does_not_move_the_position_is_pressed_again_until_the_position_then_let_go(
    ) {
        let r = seek_rig(1_500).await;
        seek_to(&r, 50_000).await.unwrap();
        // a phone that steps for each press: the position stays where it
        // was while the key is down
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        let pressed = keys(&r)
            .iter()
            .filter(|k| **k == PlayerCommand::FastForward)
            .count();
        assert!(pressed >= 2, "{:?}", keys(&r));
        assert!(!keys(&r).contains(&PlayerCommand::Release));
        r.bt.set_remote(PHONE, at(21_500));
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!keys(&r).contains(&PlayerCommand::Release));
        phone_is_at(&r, 51_500).await;
        assert_eq!(keys(&r).last(), Some(&PlayerCommand::Release));
        assert_eq!(
            keys(&r)
                .iter()
                .filter(|k| **k == PlayerCommand::Release)
                .count(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_phone_that_does_not_take_the_key_is_a_failure_and_nothing_is_held(
    ) {
        let r = seek_rig(1_500).await;
        r.bt.st.lock().unwrap().refuse_control =
            Some(BtError::Refused("NotSupported".into()));
        match seek_to(&r, 60_000).await {
            Err(VerbError::Remote(text)) => {
                assert!(text.contains("did not take the seek"), "{text}")
            }
            other => panic!("expected a failure, got {other:?}"),
        }
        r.bt.st.lock().unwrap().refuse_control = None;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(keys(&r).is_empty(), "no key was pressed and none is let go");
    }

    #[tokio::test(start_paused = true)]
    async fn a_seek_that_never_arrives_lets_go_at_its_limit() {
        let r = seek_rig(1_500).await;
        seek_to(&r, 60_000).await.unwrap();
        tokio::time::sleep(SEEK_LIMIT + Duration::from_secs(2)).await;
        assert_eq!(keys(&r).last(), Some(&PlayerCommand::Release));
        let held = keys(&r).len();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(keys(&r).len(), held, "it is over");
    }

    #[tokio::test(start_paused = true)]
    async fn turning_the_receiver_off_during_a_seek_lets_go_of_the_key() {
        let r = seek_rig(1_500).await;
        seek_to(&r, 60_000).await.unwrap();
        r.rt.disable().await.unwrap();
        assert_eq!(
            keys(&r),
            [PlayerCommand::FastForward, PlayerCommand::Release]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_seek_is_refused_without_a_position_to_seek_from_or_to_and_presses_nothing(
    ) {
        let r = rig().await;
        // not running
        assert!(matches!(
            seek_to(&r, 1_000).await,
            Err(VerbError::Invalid(_))
        ));
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        // nobody connected
        assert!(matches!(
            seek_to(&r, 1_000).await,
            Err(VerbError::Invalid(_))
        ));
        r.bt.set_connected(PHONE, true);
        // a phone that does not say where it is
        let mut blank = at(0);
        blank.player.as_mut().unwrap().position_ms = None;
        r.bt.set_remote(PHONE, blank);
        settle().await;
        assert!(matches!(
            seek_to(&r, 1_000).await,
            Err(VerbError::Invalid(_))
        ));
        r.bt.set_remote(PHONE, at(1_500));
        settle().await;
        // past the end of the track (224173 ms)
        assert!(matches!(
            seek_to(&r, 224_174).await,
            Err(VerbError::Invalid(_))
        ));
        for bad in [
            &br#"{"v":1}"#[..],
            br#"{"v":1,"position_ms":-1}"#,
            br#"{"v":1,"position_ms":"soon"}"#,
            br#"{"v":1,"position_ms":4294967296}"#,
            br#"{"v":2,"position_ms":5000}"#,
            b"not json SECRETWORD",
            b"",
        ] {
            match r.rt.dispatch_verb("receiver.bluetooth.seek", bad).await {
                Err(VerbError::Invalid(text)) => {
                    assert!(!text.contains("SECRETWORD"), "{text}")
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
        assert!(keys(&r).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_position_the_phone_reports_during_a_seek_still_reaches_the_player(
    ) {
        let (r, _link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        let mut info = at(10_000);
        info.player.as_mut().unwrap().track.duration_ms = Some(200_000);
        r.bt.set_remote(PHONE, info.clone());
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        seek_to(&r, 150_000).await.unwrap();
        info.player.as_mut().unwrap().position_ms = Some(90_000);
        r.bt.set_remote(PHONE, info.clone());
        player_told(&r, |c| {
            c.iter().any(|x| {
                matches!(x, Call::Progress(e, 200_000)
                if (90_000..95_000).contains(e))
            })
        })
        .await;
        assert_eq!(keys(&r), [PlayerCommand::FastForward]);
        info.player.as_mut().unwrap().position_ms = Some(150_200);
        r.bt.set_remote(PHONE, info);
        for _ in 0..500 {
            if keys(&r).contains(&PlayerCommand::Release) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            keys(&r),
            [PlayerCommand::FastForward, PlayerCommand::Release]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_players_knob_sets_the_phones_volume_and_the_echo_is_not_taken_for_the_phone(
    ) {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Playing, track("A", "B", "C")),
        );
        settle().await;
        let out =
            r.rt.dispatch_verb(
                "receiver.bluetooth.set_volume",
                br#"{"v":1,"percent":50}"#,
            )
            .await
            .unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["v"], 1);
        assert_eq!(r.bt.volumes_set(), [(PHONE.to_string(), 64)]);
        r.rt.dispatch_verb(
            "receiver.bluetooth.set_volume",
            br#"{"v":1,"percent":0}"#,
        )
        .await
        .unwrap();
        r.rt.dispatch_verb(
            "receiver.bluetooth.set_volume",
            br#"{"v":1,"percent":100}"#,
        )
        .await
        .unwrap();
        assert_eq!(
            r.bt.volumes_set().iter().map(|v| v.1).collect::<Vec<_>>(),
            [64, 0, 127]
        );
        for bad in [
            &br#"{"v":1,"percent":101}"#[..],
            br#"{"v":1,"percent":-1}"#,
            br#"{"v":1,"percent":"loud"}"#,
            br#"{"v":1}"#,
            br#"{"v":2,"percent":10}"#,
            b"",
        ] {
            assert!(matches!(
                r.rt.dispatch_verb("receiver.bluetooth.set_volume", bad)
                    .await,
                Err(VerbError::Invalid(_))
            ));
        }
        assert_eq!(r.bt.volumes_set().len(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_volume_the_player_set_does_not_come_back_as_the_phone_moving_it()
    {
        let (r, _link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(Some(127), PlayStatus::Playing, track("A", "B", "C")),
        );
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        r.rt.dispatch_verb(
            "receiver.bluetooth.set_volume",
            br#"{"v":1,"percent":30}"#,
        )
        .await
        .unwrap();
        // the stack reports the write back as the phone's volume
        r.bt.set_remote(
            PHONE,
            remote(Some(raw_of(30)), PlayStatus::Playing, track("A", "B", "C")),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(volumes(&r).is_empty(), "{:?}", r.player.calls());
        // a change the phone makes after it is the phone's
        r.bt.set_remote(
            PHONE,
            remote(Some(100), PlayStatus::Playing, track("A", "B", "C")),
        );
        player_told(&r, |c| c.contains(&Call::Volume(79))).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_phones_volume_is_refused_when_there_is_none_to_set_and_when_the_stack_will_not(
    ) {
        let r = rig().await;
        let say = |body: &'static str| {
            let rt = r.rt.clone();
            async move {
                rt.dispatch_verb(
                    "receiver.bluetooth.set_volume",
                    body.as_bytes(),
                )
                .await
            }
        };
        assert!(matches!(
            say(r#"{"v":1,"percent":10}"#).await,
            Err(VerbError::Invalid(_))
        ));
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        assert!(matches!(
            say(r#"{"v":1,"percent":10}"#).await,
            Err(VerbError::Invalid(_))
        ));
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(
            PHONE,
            remote(None, PlayStatus::Playing, track("A", "B", "C")),
        );
        settle().await;
        assert!(matches!(
            say(r#"{"v":1,"percent":10}"#).await,
            Err(VerbError::Invalid(_))
        ));
        r.bt.set_remote(
            PHONE,
            remote(Some(40), PlayStatus::Playing, track("A", "B", "C")),
        );
        settle().await;
        r.bt.st.lock().unwrap().refuse_control =
            Some(BtError::Refused("NotAuthorized".into()));
        assert!(matches!(
            say(r#"{"v":1,"percent":10}"#).await,
            Err(VerbError::Remote(_))
        ));
        assert!(r.bt.volumes_set().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_player_is_told_how_far_into_the_phones_track_it_is() {
        let (r, _link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        let mut info =
            remote(Some(127), PlayStatus::Playing, track("A", "B", "C"));
        info.player.as_mut().unwrap().position_ms = Some(60_000);
        info.player.as_mut().unwrap().track.duration_ms = Some(200_000);
        r.bt.set_remote(PHONE, info.clone());
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        player_told(&r, |c| {
            c.iter().any(|x| {
                matches!(x, Call::Progress(e, 200_000)
                if (60_000..65_000).contains(e))
            })
        })
        .await;
        // a pause stops the clock: what is told does not run on
        info.player.as_mut().unwrap().status = PlayStatus::Paused;
        info.player.as_mut().unwrap().position_ms = Some(90_000);
        r.bt.set_remote(PHONE, info.clone());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let told: Vec<u64> = r
            .player
            .calls()
            .iter()
            .filter_map(|c| match c {
                Call::Progress(e, _) => Some(*e),
                _ => None,
            })
            .collect();
        let last = *told.last().unwrap();
        assert_eq!(last, 90_000, "{told:?}");
        // a seek is a new position
        info.player.as_mut().unwrap().position_ms = Some(10_000);
        r.bt.set_remote(PHONE, info);
        player_told(&r, |c| c.contains(&Call::Progress(10_000, 200_000))).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_phone_that_names_no_length_gives_the_player_no_progress() {
        let (r, _link) = stream_rig().await;
        r.bt.set_connected(PHONE, true);
        let mut t = track("A", "B", "C");
        t.duration_ms = None;
        r.bt.set_remote(PHONE, remote(Some(127), PlayStatus::Playing, t));
        r.bt.transport_is(TPATH, TransportState::Pending);
        word_is(&r, "streaming").await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !r.player
                .calls()
                .iter()
                .any(|c| matches!(c, Call::Progress(..))),
            "{:?}",
            r.player.calls()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_phone_that_lets_its_player_be_browsed_says_so() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_remote(PHONE, browsable_remote(Some(50)));
        settle().await;
        let j = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert_eq!(j["remote"]["player"]["browsable"], true);
        r.bt.set_remote(
            PHONE,
            remote(Some(50), PlayStatus::Playing, track("A", "B", "C")),
        );
        settle().await;
        let j = serde_json::to_value(r.rt.get_state().await).unwrap();
        assert_eq!(j["remote"]["player"]["browsable"], false);
    }

    #[tokio::test(start_paused = true)]
    async fn a_phone_that_cannot_be_browsed_lists_nothing_and_opens_nothing() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_library(PHONE, root_listing());
        r.bt.set_remote(
            PHONE,
            remote(Some(50), PlayStatus::Playing, track("A", "B", "C")),
        );
        settle().await;
        let out =
            r.rt.dispatch_verb("receiver.bluetooth.list_items", br#"{"v":1}"#)
                .await
                .unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["v"], 1);
        assert_eq!(j["items"], serde_json::json!([]));
        for (verb, body) in [
            (
                "receiver.bluetooth.open_folder",
                format!(r#"{{"v":1,"path":"{P0}/Filesystem"}}"#),
            ),
            (
                "receiver.bluetooth.play_item",
                format!(r#"{{"v":1,"path":"{P0}/Filesystem/i1"}}"#),
            ),
        ] {
            assert!(
                matches!(
                    r.rt.dispatch_verb(verb, body.as_bytes()).await,
                    Err(VerbError::Invalid(_))
                ),
                "{verb}"
            );
        }
        assert!(r.bt.browsed().is_empty());
        // nobody connected at all lists nothing, too
        let r2 = rig().await;
        r2.rt.enable().await.unwrap();
        let out = r2
            .rt
            .dispatch_verb("receiver.bluetooth.list_items", b"")
            .await
            .unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["items"], serde_json::json!([]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_browsable_phones_library_lists_opens_and_plays_only_what_it_listed(
    ) {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_library(PHONE, root_listing());
        r.bt.set_remote(PHONE, browsable_remote(Some(50)));
        settle().await;
        let out =
            r.rt.dispatch_verb("receiver.bluetooth.list_items", br#"{"v":1}"#)
                .await
                .unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["folder"], "Library");
        assert_eq!(j["items"][0]["name"], "Files");
        assert_eq!(j["items"][0]["type"], "folder");
        assert_eq!(j["items"][1]["type"], "audio");
        assert_eq!(j["items"][1]["playable"], true);
        assert_eq!(j["items"][2]["type"], "video");
        assert_eq!(j["items"][2]["playable"], false);
        // before anything is listed nothing can be opened or played
        let open = |p: String| {
            let rt = r.rt.clone();
            async move {
                let body = format!(r#"{{"v":1,"path":"{p}"}}"#);
                rt.dispatch_verb(
                    "receiver.bluetooth.open_folder",
                    body.as_bytes(),
                )
                .await
            }
        };
        let play = |p: String| {
            let rt = r.rt.clone();
            async move {
                let body = format!(r#"{{"v":1,"path":"{p}"}}"#);
                rt.dispatch_verb(
                    "receiver.bluetooth.play_item",
                    body.as_bytes(),
                )
                .await
            }
        };
        // a folder opens, and the answer is what is in it
        let out = open(format!("{P0}/Filesystem")).await.unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["v"], 1);
        assert!(j["items"].is_array());
        assert_eq!(r.bt.browsed(), [format!("open {P0}/Filesystem")]);
        // an item plays; the answer is the state
        let out = play(format!("{P0}/Filesystem/i1")).await.unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(j["state"]["remote"]["device"]["address"], PHONE);
        // refused: a folder is not played, a song is not opened, a video
        // cannot be played, and nothing the library did not list is touched
        for refused in [
            play(format!("{P0}/Filesystem")).await,
            open(format!("{P0}/Filesystem/i1")).await,
            play(format!("{P0}/Filesystem/i2")).await,
            open("/org/bluez/hci0".to_string()).await,
            play("/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72".to_string()).await,
            play(format!("{P0}/Filesystem/never_listed")).await,
            open("../../etc".to_string()).await,
        ] {
            assert!(
                matches!(refused, Err(VerbError::Invalid(_))),
                "{refused:?}"
            );
        }
        assert_eq!(
            r.bt.browsed(),
            [
                format!("open {P0}/Filesystem"),
                format!("play {P0}/Filesystem/i1")
            ]
        );
        // a bad payload is refused and not echoed
        match r
            .rt
            .dispatch_verb(
                "receiver.bluetooth.play_item",
                b"{\"path\": 7} SECRETWORD",
            )
            .await
        {
            Err(VerbError::Invalid(t)) => assert!(!t.contains("SECRETWORD")),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn what_a_listing_handed_out_is_forgotten_with_the_phone() {
        let r = rig().await;
        r.bt.add_paired(PHONE, "Test phone");
        r.rt.enable().await.unwrap();
        r.bt.set_connected(PHONE, true);
        r.bt.set_library(PHONE, root_listing());
        r.bt.set_remote(PHONE, browsable_remote(Some(50)));
        settle().await;
        r.rt.dispatch_verb("receiver.bluetooth.list_items", b"")
            .await
            .unwrap();
        r.bt.set_connected(PHONE, false);
        settle().await;
        r.bt.set_connected(PHONE, true);
        settle().await;
        let body = format!(r#"{{"v":1,"path":"{P0}/Filesystem"}}"#);
        assert!(matches!(
            r.rt.dispatch_verb(
                "receiver.bluetooth.open_folder",
                body.as_bytes()
            )
            .await,
            Err(VerbError::Invalid(_))
        ));
        assert!(r.bt.browsed().is_empty());
    }
}
