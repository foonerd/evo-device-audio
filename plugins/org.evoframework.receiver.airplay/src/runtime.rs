// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The receiver's lifecycle.
//!
//! Disabled is the default and means nothing is open and nothing is
//! registered: no listener, no accepted connection, no mDNS entry. Enabling
//! binds the control port first, then registers the device with the local
//! mDNS daemon pointing at it, then serves. A bind that fails leaves the
//! receiver enabled but `degraded` with a reason code; so does an mDNS daemon
//! that is absent, in which case the listener is closed again (nothing is
//! left half open) and the registration is retried. Disabling withdraws the
//! registration, ends the running session and closes every socket.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};

use evo_airplay::{
    AudioSink, Event, Receiver, SessionControl, SessionGate, SinkError,
    SinkFactory,
};
use evo_plugin_sdk::contract::AssetCache;
use evo_plugin_sdk::contract::{
    ExternalAddressing, SubjectAnnouncement, SubjectAnnouncer,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::conduct::Conduct;
use crate::dacp::{self, Dacp, DacpError};
use crate::lan::LanGate;
use crate::mdns::{Advertiser, Loss, Registered, Registration, ServiceRecords};
use crate::player::{Player, PlayerError, Tags};
use crate::sink::{EndCapture, LoopbackSink, Note, PcmOpener};
use crate::state::{self, Persisted};

/// Subject type of the receiver's state.
pub const SUBJECT_TYPE: &str = "audio_receiver_airplay";
/// Addressing scheme of the singleton.
pub const SUBJECT_SCHEME: &str = "evo.audio.receiver.airplay";
/// Addressing value of the singleton.
pub const SUBJECT_VALUE: &str = "local";

/// The verbs this plugin answers.
pub const VERBS: [&str; 5] = [
    "receiver.airplay.get_state",
    "receiver.airplay.enable",
    "receiver.airplay.disable",
    "receiver.airplay.control",
    "receiver.airplay.seek",
];

/// The largest cover taken from a sender, in bytes.
pub const COVER_MAX: usize = 2 * 1024 * 1024;

/// The longest track a position is taken for (seven days), in milliseconds.
pub const POSITION_MAX_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// How many alternative names are tried before the receiver reports that
/// none is free.
const MAX_NAME_ATTEMPTS: u32 = 9;

/// The shortest and longest pairing password accepted, in characters.
pub const PASSWORD_LEN: std::ops::RangeInclusive<usize> = 1..=128;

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

/// Where the receiver stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Off. Nothing is open and nothing is registered.
    Disabled,
    /// Enabled and starting.
    Starting,
    /// Enabled, listening and registered; no sender is streaming.
    Advertising,
    /// A sender is streaming.
    Session {
        /// The sender's address.
        peer: String,
        /// When the stream began, in milliseconds since the epoch.
        since_ms: u64,
    },
    /// Enabled but something could not be opened; the code says what.
    Degraded(String),
}

impl Status {
    /// The wire word.
    pub fn word(&self) -> &'static str {
        match self {
            Status::Disabled => "disabled",
            Status::Starting => "starting",
            Status::Advertising => "advertising",
            Status::Session { .. } => "session",
            Status::Degraded(_) => "degraded",
        }
    }
}

/// A running stream, as shown to the operator.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionInfo {
    /// The sender's address.
    pub peer: String,
    /// When the stream began, in milliseconds since the epoch.
    pub since_ms: u64,
}

/// The envelope the verbs return and the subject carries. It never holds the
/// password; it says only whether there is one.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Envelope {
    /// Wire version.
    pub v: u32,
    /// `disabled` | `starting` | `advertising` | `session` | `degraded`.
    pub state: &'static str,
    /// Reason code when `degraded`, else absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The operator switch.
    pub enabled: bool,
    /// Name senders show.
    pub friendly_name: String,
    /// TCP control port; `0` until the first start.
    pub port: u16,
    /// `true` when there is no password, so any device on the local network
    /// may pair and stream.
    pub open: bool,
    /// The running stream, while there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionInfo>,
    /// What the sender says of its own player, while it streams. Same shape
    /// as the Bluetooth sink's `remote`, without a volume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteBrief>,
    /// Milliseconds since the Unix epoch at the last change.
    pub last_update_at_ms: u64,
}

/// The sender, as shown beside its player.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DeviceBrief {
    /// The sender's address.
    pub address: String,
}

/// The track the sender says it is playing.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct TrackBrief {
    /// Title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Artist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// Album.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// Length in milliseconds, once the sender has said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl TrackBrief {
    fn is_empty(&self) -> bool {
        *self == TrackBrief::default()
    }
}

/// The sender's player.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PlayerBrief {
    /// `playing` or `paused`.
    pub status: &'static str,
    /// What it says it is playing.
    #[serde(skip_serializing_if = "TrackBrief::is_empty")]
    pub track: TrackBrief,
    /// How far into the track it was when the sender last reported, in
    /// milliseconds. The live number is the player's `now_playing`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<u64>,
    /// Whether the sender said where its remote control is, so that
    /// `control` and `seek` have somewhere to go.
    pub controllable: bool,
    /// Whether the sender's library can be browsed from here: never, for an
    /// AirPlay sender.
    pub browsable: bool,
}

/// A streaming sender and its player.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RemoteBrief {
    /// The sender.
    pub device: DeviceBrief,
    /// Its player.
    pub player: PlayerBrief,
}

/// What a streaming sender has said of itself.
struct RemoteState {
    peer: dacp::Peer,
    identity: Option<dacp::Identity>,
    paused: bool,
    /// The title, artist and album the sender last stated, and the cover.
    tags: Tags,
    elapsed_ms: Option<u64>,
    duration_ms: Option<u64>,
}

/// What the receiver plays through: the player it asks, and the device its
/// audio is written to.
#[derive(Clone)]
pub struct Audio {
    player: Arc<dyn Player>,
    pcm: Arc<dyn PcmOpener>,
}

impl Audio {
    /// The player and the device opener.
    pub fn new(player: Arc<dyn Player>, pcm: Arc<dyn PcmOpener>) -> Self {
        Self { player, pcm }
    }
}

/// How the runtime binds and retries.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// The control port asked for the first time (`0` asks for any).
    pub preferred_port: u16,
    /// Fixed friendly name; `None` reads the host name.
    pub friendly_name: Option<String>,
    /// How long to wait before retrying a registration that failed.
    pub retry_every: Duration,
    /// How often a running stream checks that the player still has its
    /// capture.
    pub watch_every: Duration,
    /// How long a refusal because another capture is playing stays shown.
    /// Nothing the receiver can ask the player says when that capture ends
    /// (asking to play would start one), so the refusal is shown as the last
    /// one and cleared after this long; a sender that asks again is judged
    /// afresh and the block is shown again if it still holds.
    pub busy_hold: Duration,
}

impl RuntimeConfig {
    /// Production wiring.
    pub fn production() -> Self {
        Self {
            preferred_port: 7000,
            friendly_name: None,
            retry_every: Duration::from_secs(15),
            watch_every: Duration::from_secs(1),
            busy_hold: Duration::from_secs(60),
        }
    }
}

struct Running {
    serve: JoinHandle<()>,
    events: JoinHandle<()>,
    control: SessionControl,
    registration: Option<Box<dyn Registration>>,
    /// Which start this is, so a loss reported for an earlier registration
    /// is not mistaken for this one's.
    generation: u64,
}

struct Inner {
    persisted: Persisted,
    password: Option<String>,
    status: Status,
    running: Option<Running>,
    retry: Option<JoinHandle<()>>,
    /// The running stream's work with the player.
    session: Option<Conduct>,
    /// What the streaming sender has said of its player.
    remote: Option<RemoteState>,
    /// Why the receiver is degraded once the running stream is over.
    after_session: Option<&'static str>,
    /// Counts starts.
    generation: u64,
    /// How many names this device has had to give up because another device
    /// on the network was using them. The name shown is the base name for
    /// `0`, and `<base> #<n + 1>` after.
    name_attempt: u32,
    /// Watches a refusal's cause, to clear the degraded state when it goes.
    recheck: Option<JoinHandle<()>>,
}

/// The runtime behind the verbs.
pub struct ReceiverRuntime {
    state_dir: PathBuf,
    credentials_dir: PathBuf,
    cfg: RuntimeConfig,
    advertiser: Arc<dyn Advertiser>,
    audio: Audio,
    /// The sender's remote control.
    dacp: Arc<dyn Dacp>,
    /// Where covers are put, when the framework has one.
    assets: Option<Arc<dyn AssetCache>>,
    inner: Mutex<Inner>,
    publisher: StdMutex<Option<Arc<dyn SubjectAnnouncer>>>,
}

/// A verb failed.
#[derive(Debug, thiserror::Error)]
pub enum VerbError {
    /// The verb is not one of ours.
    #[error("unknown request type {0:?}")]
    Unknown(String),
    /// The payload was refused. The text never contains the payload.
    #[error("{0}")]
    Invalid(String),
    /// A persisted value could not be written.
    #[error("{0}")]
    State(#[from] state::StateError),
    /// The sender's remote control could not be reached or would not take
    /// the command. It may take it later.
    #[error("{0}")]
    Remote(String),
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The host name, used as the friendly name.
pub fn host_friendly_name() -> String {
    let host = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "evo".to_string());
    format!("{host} (evo)")
}

/// Check a password a sender will type. The reason never contains it.
pub fn validate_password(password: &str) -> Result<(), VerbError> {
    let len = password.chars().count();
    if !PASSWORD_LEN.contains(&len) || password.chars().any(char::is_control) {
        return Err(VerbError::Invalid(format!(
            "the password must be {} to {} printable characters",
            PASSWORD_LEN.start(),
            PASSWORD_LEN.end()
        )));
    }
    Ok(())
}

#[derive(Deserialize)]
struct ControlPayload {
    #[serde(default)]
    v: Option<u32>,
    action: String,
}

#[derive(Deserialize)]
struct SeekPayload {
    #[serde(default)]
    v: Option<u32>,
    position_ms: u64,
}

fn check_version(v: Option<u32>) -> Result<(), VerbError> {
    if v.is_some_and(|v| v != 1) {
        return Err(VerbError::Invalid("unsupported payload version".into()));
    }
    Ok(())
}

/// Read the command out of a `control` payload. Nothing the payload says is
/// repeated in an error.
fn parse_control(payload: &[u8]) -> Result<dacp::Command, VerbError> {
    let parsed: ControlPayload =
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid(
                "the payload is not a valid control request".into(),
            )
        })?;
    check_version(parsed.v)?;
    dacp::Command::parse(&parsed.action).ok_or_else(|| {
        VerbError::Invalid(
            "the action must be one of play, pause, stop, next, previous"
                .into(),
        )
    })
}

/// Read the position out of a `seek` payload.
fn parse_seek(payload: &[u8]) -> Result<u64, VerbError> {
    let parsed: SeekPayload =
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid("the payload is not a valid seek request".into())
        })?;
    check_version(parsed.v)?;
    if parsed.position_ms > POSITION_MAX_MS {
        return Err(VerbError::Invalid(
            "the position is longer than any track".into(),
        ));
    }
    Ok(parsed.position_ms)
}

/// Whether `data` begins as a JPEG or a PNG image.
fn is_cover(data: &[u8]) -> bool {
    data.starts_with(&[0xFF, 0xD8, 0xFF])
        || data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
}

/// The content hash of a cover: its SHA-256 as 64 lowercase hexadecimal
/// digits, which is how the asset cache names it.
fn cover_hash(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(data) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The streaming sender, its remote control, and the track length when known.
struct Target {
    peer: dacp::Peer,
    identity: dacp::Identity,
    duration_ms: Option<u64>,
}

#[derive(Deserialize)]
struct EnablePayload {
    #[serde(default)]
    v: Option<u32>,
    #[serde(default)]
    password: Option<String>,
}

/// Read the optional password out of an `enable` payload. Nothing the
/// payload says is repeated in an error.
fn parse_enable(payload: &[u8]) -> Result<Option<String>, VerbError> {
    if payload.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let parsed: EnablePayload =
        serde_json::from_slice(payload).map_err(|_| {
            VerbError::Invalid(
                "the payload is not a valid enable request".into(),
            )
        })?;
    if parsed.v.is_some_and(|v| v != 1) {
        return Err(VerbError::Invalid("unsupported payload version".into()));
    }
    if let Some(password) = &parsed.password {
        validate_password(password)?;
    }
    Ok(parsed.password)
}

/// The gate every receiver is built with: local-network peers only, and one
/// stream at a time.
fn receiver_gate() -> Arc<dyn SessionGate> {
    Arc::new(LanGate::new())
}

impl ReceiverRuntime {
    /// Open the runtime. Nothing is bound; call
    /// [`ReceiverRuntime::reconcile_on_load`] to honour a persisted switch.
    pub fn open(
        state_dir: &Path,
        credentials_dir: &Path,
        cfg: RuntimeConfig,
        advertiser: Arc<dyn Advertiser>,
        audio: Audio,
    ) -> Self {
        let persisted = state::load(state_dir);
        let password = persisted
            .enabled
            .then(|| state::load_password(credentials_dir))
            .flatten();
        Self {
            state_dir: state_dir.to_path_buf(),
            credentials_dir: credentials_dir.to_path_buf(),
            cfg,
            advertiser,
            audio,
            dacp: Arc::new(dacp::NoDacp),
            assets: None,
            inner: Mutex::new(Inner {
                persisted,
                password,
                status: Status::Disabled,
                running: None,
                retry: None,
                session: None,
                remote: None,
                after_session: None,
                generation: 0,
                name_attempt: 0,
                recheck: None,
            }),
            publisher: StdMutex::new(None),
        }
    }

    /// Reach the sender's remote control with `dacp`.
    pub fn with_dacp(mut self, dacp: Arc<dyn Dacp>) -> Self {
        self.dacp = dacp;
        self
    }

    /// Put covers the sender supplies in `assets`.
    pub fn with_assets(mut self, assets: Option<Arc<dyn AssetCache>>) -> Self {
        self.assets = assets;
        self
    }

    /// The name senders show: the base name, or after a collision the base
    /// name with a number, as the mDNS daemon itself names a second device.
    fn friendly_name(&self, attempt: u32) -> String {
        let base = self
            .cfg
            .friendly_name
            .clone()
            .unwrap_or_else(host_friendly_name);
        if attempt == 0 {
            base
        } else {
            format!("{base} #{}", attempt + 1)
        }
    }

    fn envelope_of(&self, g: &Inner) -> Envelope {
        Envelope {
            v: 1,
            state: g.status.word(),
            reason: match &g.status {
                Status::Degraded(r) => Some(r.clone()),
                _ => None,
            },
            enabled: g.persisted.enabled,
            friendly_name: self.friendly_name(g.name_attempt),
            port: g.persisted.port,
            open: g.password.is_none(),
            session: match &g.status {
                Status::Session { peer, since_ms } => Some(SessionInfo {
                    peer: peer.clone(),
                    since_ms: *since_ms,
                }),
                _ => None,
            },
            remote: g.remote.as_ref().map(|r| RemoteBrief {
                device: DeviceBrief {
                    address: canonical(r.peer.ip()),
                },
                player: PlayerBrief {
                    status: if r.paused { "paused" } else { "playing" },
                    track: TrackBrief {
                        title: r.tags.title.clone(),
                        artist: r.tags.artist.clone(),
                        album: r.tags.album.clone(),
                        duration_ms: r.duration_ms,
                    },
                    position_ms: r.elapsed_ms,
                    controllable: r.identity.is_some(),
                    browsable: false,
                },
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
            tracing::debug!(error = %e, "audio_receiver_airplay republish failed");
        }
    }

    /// Bring the receiver up when the persisted switch says on.
    pub async fn reconcile_on_load(self: &Arc<Self>) {
        let on = self.inner.lock().await.persisted.enabled;
        if on {
            let _ = self.start_inner(false).await;
        }
    }

    async fn start(self: &Arc<Self>) -> Envelope {
        self.start_inner(false).await
    }

    async fn start_inner(self: &Arc<Self>, from_retry: bool) -> Envelope {
        let mut g = self.inner.lock().await;
        if g.running.is_some() {
            return self.envelope_of(&g);
        }
        // A pending retry is superseded by this start; the retry task itself
        // is already running and simply finishes.
        match g.retry.take() {
            Some(pending) if !from_retry => pending.abort(),
            _ => {}
        }
        g.status = Status::Starting;
        let name = self.friendly_name(g.name_attempt);
        let password = g.password.clone();
        let wanted = if g.persisted.port != 0 {
            g.persisted.port
        } else {
            self.cfg.preferred_port
        };

        let build = |port: u16| {
            let mut builder = Receiver::builder()
                .name(name.clone())
                .port(port)
                .identity_path(self.state_dir.join("airplay-identity"))
                .gate(receiver_gate());
            if let Some(password) = &password {
                builder = builder.password(password.clone());
            }
            builder.build()
        };
        let bind = |port: u16| async move {
            let receiver = build(port)?;
            receiver.bind().await
        };
        let bound = match bind(wanted).await {
            Ok(b) => b,
            Err(e) if wanted != 0 => {
                tracing::warn!(port = wanted, error = %e, "the control port is unavailable; choosing another");
                match bind(0).await {
                    Ok(b) => b,
                    Err(e) => {
                        return self
                            .degrade(&mut g, "port_bind_failed", &e.to_string())
                            .await;
                    }
                }
            }
            Err(e) => {
                return self
                    .degrade(&mut g, "port_bind_failed", &e.to_string())
                    .await;
            }
        };

        let port = bound.port();
        let receiver = bound.receiver();
        let records = ServiceRecords {
            airplay_name: name.clone(),
            raop_name: receiver.raop_instance_name(),
            port,
            airplay_txt: receiver.txt_records(),
            raop_txt: receiver.raop_txt_records(),
        };
        let control = receiver.session_control();
        // Nothing is advertised that cannot be played: the substream must
        // open now. A device that would accept a sender and then refuse it
        // is worse than one that is not on the network.
        if let Err(e) = self.playable().await {
            drop(bound);
            let env = self
                .degrade(&mut g, "loopback_unavailable", &e.to_string())
                .await;
            self.schedule_retry(&mut g);
            return env;
        }
        let Registered { registration, lost } =
            match self.advertiser.register(&records).await {
                Ok(r) => r,
                Err(e) => {
                    // Nothing may be left half open: the listener goes with it.
                    drop(bound);
                    let env = self
                        .degrade(&mut g, "avahi_unavailable", &e.to_string())
                        .await;
                    self.schedule_retry(&mut g);
                    return env;
                }
            };

        if port != g.persisted.port {
            g.persisted.port = port;
            if let Err(e) = state::save(&self.state_dir, &g.persisted) {
                tracing::warn!(error = %e, "receiver port not persisted; it will change on restart");
            }
        }
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let (notes_tx, mut notes_rx) = tokio::sync::mpsc::unbounded_channel();
        let factory = self.sink_factory(notes_tx);
        let serve = tokio::spawn(async move {
            if let Err(e) =
                bound.run(move |r, c| factory(r, c), events_tx).await
            {
                tracing::warn!(error = %e, "the AirPlay listener stopped");
            }
        });
        let rt = Arc::clone(self);
        let events = tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = events_rx.recv() => match event {
                        Some(event) => rt.on_event(event).await,
                        None => break,
                    },
                    note = notes_rx.recv() => match note {
                        Some(note) => rt.on_note(note).await,
                        None => break,
                    },
                }
            }
        });
        g.generation += 1;
        let generation = g.generation;
        g.running = Some(Running {
            serve,
            events,
            control,
            registration: Some(registration),
            generation,
        });
        g.status = Status::Advertising;
        let env = self.envelope_of(&g);
        drop(g);
        // If the daemon loses the registration (another device took the
        // name, or the daemon restarted), start again.
        self.watch_loss(lost, generation);
        // A capture left in the player by a receiver that is gone is taken
        // out; nothing else can be writing to it.
        self.clear_stale_capture().await;
        self.publish(&env).await;
        env
    }

    /// While the receiver is degraded by a refused stream, ask now and then
    /// whether the cause is gone, and say so when it is.
    fn watch_cause(self: &Arc<Self>, reason: &'static str) -> JoinHandle<()> {
        let rt = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let wait = if reason == "capture_busy" {
                    rt.cfg.busy_hold
                } else {
                    rt.cfg.retry_every
                };
                tokio::time::sleep(wait).await;
                {
                    let g = rt.inner.lock().await;
                    let still = g.running.is_some()
                        && g.status == Status::Degraded(reason.to_string());
                    if !still {
                        return;
                    }
                }
                let fixed = match reason {
                    "loopback_unavailable" => rt.playable().await.is_ok(),
                    // Held for `busy_hold`, then shown no more.
                    "capture_busy" => true,
                    _ => rt.audio.player.end_capture().await.is_ok(),
                };
                if !fixed {
                    continue;
                }
                let env = {
                    let mut g = rt.inner.lock().await;
                    if g.running.is_none()
                        || g.status != Status::Degraded(reason.to_string())
                    {
                        return;
                    }
                    g.status = Status::Advertising;
                    rt.envelope_of(&g)
                };
                rt.publish(&env).await;
                return;
            }
        })
    }

    fn watch_loss(
        self: &Arc<Self>,
        lost: tokio::sync::oneshot::Receiver<Loss>,
        generation: u64,
    ) {
        let rt = Arc::clone(self);
        tokio::spawn(async move {
            if let Ok(loss) = lost.await {
                rt.on_registration_lost(loss, generation).await;
            }
        });
    }

    /// Whether the audio device opens right now. A few tries: a stream that
    /// has just ended may still be closing it.
    async fn playable(&self) -> Result<(), SinkError> {
        let mut last = SinkError::new("the audio device did not open");
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let opener = self.audio.pcm.clone();
            let opened = tokio::task::spawn_blocking(move || {
                opener.open(44_100, 2).map(drop)
            })
            .await;
            match opened {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(e)) => last = e,
                Err(e) => last = SinkError::new(e.to_string()),
            }
        }
        Err(last)
    }

    /// Ask the player to drop any capture it holds. The first ask is made
    /// now; if the player is not answering yet (this plugin may have loaded
    /// before it), asking goes on in the background until it does, and stops
    /// if a stream has begun, since that capture is not stale.
    async fn clear_stale_capture(self: &Arc<Self>) {
        let ask = |player: Arc<dyn Player>| async move {
            tokio::time::timeout(Duration::from_secs(2), player.end_capture())
                .await
                .map_err(|_| ())
                .and_then(|r| r.map_err(|_| ()))
        };
        if ask(self.audio.player.clone()).await.is_ok() {
            return;
        }
        let rt = Arc::clone(self);
        tokio::spawn(async move {
            for _ in 0..20 {
                tokio::time::sleep(rt.cfg.retry_every).await;
                {
                    let g = rt.inner.lock().await;
                    if g.running.is_none() || g.session.is_some() {
                        return;
                    }
                }
                if ask(rt.audio.player.clone()).await.is_ok() {
                    return;
                }
            }
        });
    }

    /// The registration stopped standing. Close everything and start again:
    /// after a collision with the next name, after the daemon went away as
    /// soon as it is back (and degraded, retrying, until then).
    async fn on_registration_lost(
        self: &Arc<Self>,
        loss: Loss,
        generation: u64,
    ) {
        {
            let mut g = self.inner.lock().await;
            let current = g
                .running
                .as_ref()
                .is_some_and(|r| r.generation == generation);
            if !current || !g.persisted.enabled {
                return;
            }
            if loss == Loss::Collision {
                g.name_attempt += 1;
                tracing::warn!(
                    attempt = g.name_attempt,
                    "another device is using the name; choosing another"
                );
            } else {
                tracing::warn!("the mDNS daemon went away; registering again");
            }
            if g.name_attempt > MAX_NAME_ATTEMPTS {
                g.name_attempt = 0;
                drop(g);
                self.stop().await;
                let mut g = self.inner.lock().await;
                let env = self
                    .degrade(&mut g, "name_unavailable", "every name was taken")
                    .await;
                self.schedule_retry(&mut g);
                drop(env);
                return;
            }
        }
        self.stop().await;
        let _ = self.start_inner(true).await;
    }

    fn schedule_retry(self: &Arc<Self>, g: &mut Inner) {
        let rt = Arc::clone(self);
        let every = self.cfg.retry_every;
        g.retry = Some(tokio::spawn(async move {
            tokio::time::sleep(every).await;
            let still_wanted = {
                let g = rt.inner.lock().await;
                g.persisted.enabled && g.running.is_none()
            };
            if still_wanted {
                let _ = rt.start_inner(true).await;
            }
        }));
    }

    /// The sink the library gets for each stream. It is created before the
    /// sender is told yes, so everything that can refuse does so here: the
    /// device must open, and the player must take the capture. A stream is
    /// never accepted and then silenced.
    fn sink_factory(&self, notes: UnboundedSender<Note>) -> SinkFactory {
        let audio = self.audio.clone();
        let handle = tokio::runtime::Handle::current();
        Arc::new(move |rate, channels| {
            if rate != 44_100 || channels != 2 {
                return Err(SinkError::new(format!(
                    "the capture is 44.1 kHz stereo, not {rate} Hz and {channels} channels"
                )));
            }
            let pcm = match audio.pcm.open(rate, channels) {
                Ok(pcm) => pcm,
                Err(e) => {
                    let _ = notes.send(Note::Refused("loopback_unavailable"));
                    return Err(e);
                }
            };
            let asked = handle.block_on(tokio::time::timeout(
                crate::player::CALL_BUDGET,
                audio.player.play_capture(&Tags::default()),
            ));
            match asked {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    drop(pcm);
                    // Another capture playing is a named block of its own;
                    // anything else the player says is a refusal.
                    let reason = if e == PlayerError::Busy {
                        "capture_busy"
                    } else {
                        "playback_refused"
                    };
                    let _ = notes.send(Note::Refused(reason));
                    return Err(SinkError::new(format!(
                        "the player did not take the capture: {e}"
                    )));
                }
                Err(_) => {
                    drop(pcm);
                    let _ = notes.send(Note::Refused("playback_refused"));
                    return Err(SinkError::new(
                        "the player did not answer in time",
                    ));
                }
            }
            let end = EndCapture::new(handle.clone(), audio.player.clone());
            let sink: Box<dyn AudioSink> =
                Box::new(LoopbackSink::new(pcm, notes.clone(), Some(end)));
            Ok(sink)
        })
    }

    async fn on_note(self: &Arc<Self>, note: Note) {
        let env = {
            let mut g = self.inner.lock().await;
            if g.running.is_none() {
                return;
            }
            match note {
                Note::Refused(reason) => {
                    // No stream is running: say why the last one was refused,
                    // and watch for the cause to go.
                    if !matches!(g.status, Status::Session { .. }) {
                        g.status = Status::Degraded(reason.to_string());
                        if let Some(old) = g.recheck.take() {
                            old.abort();
                        }
                        g.recheck = Some(self.watch_cause(reason));
                    }
                }
                Note::WriteFailed(why) => {
                    tracing::warn!(error = %why, "ending the stream: the device failed");
                    g.after_session = Some("loopback_unavailable");
                    if let Some(running) = g.running.as_ref() {
                        running.control.end_session();
                    }
                    return;
                }
            }
            self.envelope_of(&g)
        };
        self.publish(&env).await;
    }

    async fn on_event(&self, event: Event) {
        let mut ended = None;
        let env = {
            let mut g = self.inner.lock().await;
            if g.running.is_none() {
                return;
            }
            match event {
                Event::SessionStarted {
                    peer, peer_scope, ..
                } => {
                    if let Some(control) =
                        g.running.as_ref().map(|r| r.control.clone())
                    {
                        g.session = Some(Conduct::start(
                            self.audio.player.clone(),
                            control,
                            self.cfg.watch_every,
                        ));
                    }
                    g.after_session = None;
                    g.remote = Some(RemoteState {
                        peer: dacp::Peer::new(peer, peer_scope),
                        identity: None,
                        paused: false,
                        tags: Tags::default(),
                        elapsed_ms: None,
                        duration_ms: None,
                    });
                    g.status = Status::Session {
                        peer: peer.to_canonical().to_string(),
                        since_ms: now_ms(),
                    };
                }
                Event::Remote {
                    dacp_id,
                    active_remote,
                } => {
                    if let Some(r) = g.remote.as_mut() {
                        r.identity = Some(dacp::Identity {
                            dacp_id,
                            active_remote,
                        });
                    }
                }
                Event::Metadata {
                    title,
                    artist,
                    album,
                } => {
                    let said = Tags::from_metadata(
                        title.as_deref(),
                        artist.as_deref(),
                        album.as_deref(),
                    );
                    let Some(r) = g.remote.as_mut() else { return };
                    if said.is_another_track_than(&r.tags) {
                        // the last track's position and length are over;
                        // the sender names this one's next
                        r.elapsed_ms = None;
                        r.duration_ms = None;
                    }
                    let cover = r.tags.artwork.clone();
                    r.tags = said.with_artwork(cover);
                    let tags = r.tags.clone();
                    if let Some(conduct) = g.session.as_ref() {
                        conduct.tags(tags).await;
                    }
                }
                Event::Artwork { content_type, data } => {
                    let cover = self.take_cover(&content_type, &data).await;
                    let Some(r) = g.remote.as_mut() else { return };
                    if r.tags.artwork == cover {
                        return;
                    }
                    r.tags.artwork = cover;
                    let tags = r.tags.clone();
                    if let Some(conduct) = g.session.as_ref() {
                        conduct.tags(tags).await;
                    }
                    // a cover is not part of the state shown
                    return;
                }
                Event::Progress { elapsed, duration } => {
                    let (elapsed_ms, duration_ms) = (
                        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                    );
                    if let Some(conduct) = g.session.as_ref() {
                        conduct.progress(elapsed_ms, duration_ms).await;
                    }
                    let Some(r) = g.remote.as_mut() else { return };
                    r.elapsed_ms = Some(elapsed_ms);
                    let length = (duration_ms > 0).then_some(duration_ms);
                    if r.duration_ms == length {
                        // the position moves every second: it is told only
                        // with a change of length
                        return;
                    }
                    r.duration_ms = length;
                }
                Event::Paused(paused) => {
                    let Some(r) = g.remote.as_mut() else { return };
                    if r.paused == paused {
                        return;
                    }
                    r.paused = paused;
                }
                Event::Volume { db } => {
                    if let Some(conduct) = g.session.as_ref() {
                        conduct.volume(db);
                    }
                    return;
                }
                Event::SessionEnded => {
                    ended = g.session.take();
                    g.remote = None;
                    if matches!(g.status, Status::Session { .. }) {
                        g.status = match g.after_session.take() {
                            Some(reason) => Status::Degraded(reason.into()),
                            None => Status::Advertising,
                        };
                    }
                }
                _ => return,
            }
            self.envelope_of(&g)
        };
        // The capture is out of the player before the session is reported
        // over, or it would play silence.
        if let Some(conduct) = ended {
            conduct.finish().await;
        }
        self.publish(&env).await;
    }

    async fn degrade(
        &self,
        g: &mut tokio::sync::MutexGuard<'_, Inner>,
        reason: &str,
        detail: &str,
    ) -> Envelope {
        tracing::warn!(reason, detail, "receiver enabled but degraded");
        g.status = Status::Degraded(reason.to_string());
        let env = self.envelope_of(g);
        self.publish(&env).await;
        env
    }

    /// Withdraw the registration, end the session and close every socket. The
    /// persisted switch is left as it is, so a restart brings the receiver
    /// back.
    pub async fn shutdown(&self) {
        self.stop().await;
    }

    async fn stop(&self) {
        let mut g = self.inner.lock().await;
        if let Some(pending) = g.retry.take() {
            pending.abort();
        }
        if let Some(watch) = g.recheck.take() {
            watch.abort();
        }
        if let Some(mut running) = g.running.take() {
            // Out of sight of the network first, then out of existence.
            if let Some(registration) = running.registration.take() {
                registration.withdraw().await;
            }
            running.control.end_session();
            running.events.abort();
            running.serve.abort();
            let _ = running.serve.await;
        }
        // A stream that was running leaves the player's queue before the
        // receiver reports itself off.
        if let Some(conduct) = g.session.take() {
            conduct.finish().await;
        }
        g.after_session = None;
        g.status = Status::Disabled;
    }

    /// Turn the receiver on and persist the switch. A `password` is stored,
    /// owner-only, and required of senders; with none, any stored password is
    /// cleared and the receiver is open. Enabling a running receiver with a
    /// different password restarts it, which ends any session.
    pub async fn enable(
        self: &Arc<Self>,
        password: Option<String>,
    ) -> Result<Envelope, VerbError> {
        if let Some(password) = &password {
            validate_password(password)?;
        }
        let restart = {
            let mut g = self.inner.lock().await;
            let changed = g.password != password;
            if changed {
                state::store_password(
                    &self.credentials_dir,
                    password.as_deref(),
                )?;
                g.password = password;
            }
            if !g.persisted.enabled {
                g.persisted.enabled = true;
                state::save(&self.state_dir, &g.persisted)?;
            }
            changed && g.running.is_some()
        };
        if restart {
            self.stop().await;
        }
        Ok(self.start().await)
    }

    /// Turn the receiver off, close every socket, forget the password and
    /// persist the switch.
    pub async fn disable(&self) -> Result<Envelope, VerbError> {
        self.stop().await;
        let env = {
            let mut g = self.inner.lock().await;
            g.name_attempt = 0;
            if g.password.take().is_some() {
                state::store_password(&self.credentials_dir, None)?;
            }
            if g.persisted.enabled {
                g.persisted.enabled = false;
                state::save(&self.state_dir, &g.persisted)?;
            }
            self.envelope_of(&g)
        };
        self.publish(&env).await;
        Ok(env)
    }

    /// A cover the sender supplied, put in the asset cache: its content
    /// hash, or `None` when the sender cleared it, sent something that is not
    /// a JPEG or PNG image, or sent too much, or when there is no cache.
    async fn take_cover(
        &self,
        content_type: &str,
        data: &[u8],
    ) -> Option<String> {
        if data.is_empty() || content_type.eq_ignore_ascii_case("image/none") {
            return None;
        }
        if data.len() > COVER_MAX || !is_cover(data) {
            tracing::debug!(
                bytes = data.len(),
                "a cover that is too large or not a JPEG or PNG image was ignored"
            );
            return None;
        }
        let assets = self.assets.as_ref()?;
        let hash = cover_hash(data);
        match assets.put(&hash, data.to_vec()).await {
            Ok(()) => Some(hash),
            Err(e) => {
                tracing::warn!(error = %e, "the cover was not stored");
                None
            }
        }
    }

    /// The streaming sender and its remote control, if it has one.
    async fn remote_target(&self) -> Result<Target, VerbError> {
        let g = self.inner.lock().await;
        let Some(r) = g.remote.as_ref() else {
            return Err(VerbError::Invalid(
                "no sender is streaming to this receiver".into(),
            ));
        };
        let Some(identity) = r.identity.clone() else {
            return Err(VerbError::Invalid(
                "this sender has not said where its remote control is".into(),
            ));
        };
        Ok(Target {
            peer: r.peer,
            identity,
            duration_ms: r.duration_ms,
        })
    }

    fn dacp_failed(e: DacpError) -> VerbError {
        match e {
            DacpError::WrongHost => VerbError::Invalid(e.to_string()),
            other => VerbError::Remote(other.to_string()),
        }
    }

    /// Send a command to the streaming sender's player.
    pub async fn control(
        &self,
        command: dacp::Command,
    ) -> Result<Envelope, VerbError> {
        let target = self.remote_target().await?;
        // no lock is held while the sender is asked
        self.dacp
            .command(target.peer, &target.identity, command)
            .await
            .map_err(Self::dacp_failed)?;
        Ok(self.get_state().await)
    }

    /// Move the streaming sender's playback to `position_ms` into the track.
    pub async fn seek(&self, position_ms: u64) -> Result<Envelope, VerbError> {
        let target = self.remote_target().await?;
        if target.duration_ms.is_some_and(|d| position_ms > d) {
            return Err(VerbError::Invalid(
                "that is past the end of the track".into(),
            ));
        }
        self.dacp
            .seek(target.peer, &target.identity, position_ms)
            .await
            .map_err(Self::dacp_failed)?;
        Ok(self.get_state().await)
    }

    /// Answer one verb with its payload.
    pub async fn dispatch_verb(
        self: &Arc<Self>,
        verb: &str,
        payload: &[u8],
    ) -> Result<Vec<u8>, VerbError> {
        let env = match verb {
            "receiver.airplay.get_state" => self.get_state().await,
            "receiver.airplay.enable" => {
                self.enable(parse_enable(payload)?).await?
            }
            "receiver.airplay.disable" => self.disable().await?,
            "receiver.airplay.control" => {
                self.control(parse_control(payload)?).await?
            }
            "receiver.airplay.seek" => self.seek(parse_seek(payload)?).await?,
            other => return Err(VerbError::Unknown(other.to_string())),
        };
        Ok(
            serde_json::to_vec(&serde_json::json!({ "v": 1, "state": env }))
                .unwrap_or_default(),
        )
    }
}

/// The address a peer string was made from, for tests and the log.
pub fn canonical(addr: IpAddr) -> String {
    addr.to_canonical().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mdns::fake::FakeAdvertiser;
    use evo_airplay::sender::Sender;
    use evo_plugin_sdk::contract::ReportError;
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex as TestMutex;

    #[derive(Default)]
    struct CapturingAnnouncer {
        announces: TestMutex<Vec<SubjectAnnouncement>>,
        updates: TestMutex<Vec<serde_json::Value>>,
        /// When set, each update also records whether the capture had
        /// already been taken out of this player.
        player: TestMutex<Option<Arc<crate::player::fake::FakePlayer>>>,
        ended_at: TestMutex<Vec<(String, bool)>>,
    }

    impl std::fmt::Debug for CapturingAnnouncer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("CapturingAnnouncer").finish_non_exhaustive()
        }
    }

    type Report<'a> = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<(), ReportError>>
                + Send
                + 'a,
        >,
    >;

    impl SubjectAnnouncer for CapturingAnnouncer {
        fn announce(&self, a: SubjectAnnouncement) -> Report<'_> {
            Box::pin(async move {
                self.announces.lock().unwrap().push(a);
                Ok(())
            })
        }
        fn retract(
            &self,
            _addressing: ExternalAddressing,
            _reason: Option<String>,
        ) -> Report<'_> {
            Box::pin(async move { Ok(()) })
        }
        fn update_state(
            &self,
            _addressing: ExternalAddressing,
            state: serde_json::Value,
        ) -> Report<'_> {
            Box::pin(async move {
                if let Some(p) = self.player.lock().unwrap().as_ref() {
                    let word =
                        state["state"].as_str().unwrap_or("").to_string();
                    let ended =
                        p.calls().contains(&crate::player::fake::Call::End);
                    self.ended_at.lock().unwrap().push((word, ended));
                }
                self.updates.lock().unwrap().push(state);
                Ok(())
            })
        }
    }

    /// The sender's remote control, as a test has it: every request is
    /// recorded, and it can be told to fail.
    #[derive(Default)]
    struct FakeDacp {
        asked: TestMutex<Vec<String>>,
        fail: TestMutex<Option<DacpError>>,
    }

    impl FakeDacp {
        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
        /// How a sender is named in what was asked: its address, and the
        /// interface when it has one (`fe80::1%3`).
        fn named(peer: dacp::Peer) -> String {
            match peer.scope() {
                0 => canonical(peer.ip()),
                scope => format!("{}%{scope}", canonical(peer.ip())),
            }
        }
        fn answer(&self, what: String) -> Result<(), DacpError> {
            self.asked.lock().unwrap().push(what);
            match self.fail.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }

    #[async_trait::async_trait]
    impl Dacp for FakeDacp {
        async fn command(
            &self,
            peer: dacp::Peer,
            identity: &dacp::Identity,
            command: dacp::Command,
        ) -> Result<(), DacpError> {
            self.answer(format!(
                "{command:?} {} {}/{}",
                FakeDacp::named(peer),
                identity.dacp_id,
                identity.active_remote
            ))
        }
        async fn seek(
            &self,
            peer: dacp::Peer,
            identity: &dacp::Identity,
            position_ms: u64,
        ) -> Result<(), DacpError> {
            self.answer(format!(
                "seek {position_ms} {} {}/{}",
                FakeDacp::named(peer),
                identity.dacp_id,
                identity.active_remote
            ))
        }
    }

    /// The framework's asset cache: content-addressed, and it refuses bytes
    /// that do not hash to the name they are put under.
    #[derive(Default)]
    struct FakeAssets {
        held: TestMutex<std::collections::HashMap<String, Vec<u8>>>,
    }

    impl evo_plugin_sdk::contract::AssetCache for FakeAssets {
        fn get<'a>(
            &'a self,
            hash: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Option<Vec<u8>>,
                            evo_plugin_sdk::contract::AssetCacheError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(
                async move { Ok(self.held.lock().unwrap().get(hash).cloned()) },
            )
        }
        fn put<'a>(
            &'a self,
            hash: &'a str,
            bytes: Vec<u8>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            (),
                            evo_plugin_sdk::contract::AssetCacheError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let actual = cover_hash(&bytes);
                if actual != hash {
                    return Err(
                        evo_plugin_sdk::contract::AssetCacheError::HashMismatch {
                            expected: hash.to_string(),
                            actual,
                        },
                    );
                }
                self.held.lock().unwrap().insert(hash.to_string(), bytes);
                Ok(())
            })
        }
        fn get_or_fetch<'a>(
            &'a self,
            hash: &'a str,
            _: Box<dyn evo_plugin_sdk::contract::AssetFetcher + Send + 'static>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<u8>,
                            evo_plugin_sdk::contract::AssetCacheError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.held.lock().unwrap().get(hash).cloned().ok_or_else(|| {
                    evo_plugin_sdk::contract::AssetCacheError::Io(
                        std::io::Error::other("miss"),
                    )
                })
            })
        }
        fn delete<'a>(
            &'a self,
            hash: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            bool,
                            evo_plugin_sdk::contract::AssetCacheError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                Ok(self.held.lock().unwrap().remove(hash).is_some())
            })
        }
    }

    struct Rig {
        rt: Arc<ReceiverRuntime>,
        adv: Arc<FakeAdvertiser>,
        player: Arc<crate::player::fake::FakePlayer>,
        opener: Arc<crate::sink::fake::FakeOpener>,
        dacp: Arc<FakeDacp>,
        assets: Arc<FakeAssets>,
        state: tempfile::TempDir,
        creds: tempfile::TempDir,
    }

    fn cfg(preferred_port: u16) -> RuntimeConfig {
        RuntimeConfig {
            preferred_port,
            friendly_name: Some("Test receiver".into()),
            retry_every: Duration::from_millis(150),
            watch_every: Duration::from_millis(30),
            busy_hold: Duration::from_millis(400),
        }
    }

    fn rig_with(preferred_port: u16) -> Rig {
        let state = tempfile::tempdir().unwrap();
        let creds = tempfile::tempdir().unwrap();
        let adv = Arc::new(FakeAdvertiser::default());
        let player = crate::player::fake::FakePlayer::new();
        let opener = Arc::new(crate::sink::fake::FakeOpener::default());
        let dacp = Arc::new(FakeDacp::default());
        let assets = Arc::new(FakeAssets::default());
        let rt = Arc::new(
            ReceiverRuntime::open(
                state.path(),
                creds.path(),
                cfg(preferred_port),
                adv.clone(),
                Audio::new(player.clone(), opener.clone()),
            )
            .with_dacp(dacp.clone())
            .with_assets(Some(assets.clone())),
        );
        Rig {
            rt,
            adv,
            player,
            opener,
            dacp,
            assets,
            state,
            creds,
        }
    }

    fn rig() -> Rig {
        rig_with(0)
    }

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn live(r: &Rig) -> usize {
        r.adv.live.load(Ordering::SeqCst)
    }

    async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
        for _ in 0..300 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for: {what}");
    }

    #[tokio::test]
    async fn a_new_receiver_is_disabled_and_opens_nothing() {
        let r = rig();
        r.rt.reconcile_on_load().await;
        let e = r.rt.get_state().await;
        assert_eq!(e.state, "disabled");
        assert!(!e.enabled);
        assert_eq!(live(&r), 0, "nothing is registered");
        assert!(r.adv.published.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn enabling_registers_both_services_and_listens() {
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        assert_eq!(e.state, "advertising");
        assert!(e.enabled && e.open && e.port != 0 && e.session.is_none());
        assert_eq!(live(&r), 1);
        let published = r.adv.published.lock().unwrap().clone();
        assert_eq!(published.len(), 1);
        let rec = &published[0];
        assert_eq!(rec.port, e.port);
        assert_eq!(rec.airplay_name, "Test receiver");
        assert!(rec.raop_name.ends_with("@Test receiver"));
        assert!(rec.airplay_txt.iter().any(|t| t.starts_with("deviceid=")));
        assert!(rec.raop_txt.iter().any(|t| t == "et=0,4"));
        assert!(!rec.raop_txt.iter().any(|t| t.starts_with("pw=")));
        // The listener is real and an open receiver pairs with the fixed code.
        assert!(Sender::connect(addr(e.port), "3939").await.is_ok());
    }

    const FRAMES: &[u8] =
        include_bytes!("../../../crates/evo-airplay/tests/data/tone_lr.frames");
    const KEY: [u8; 32] = [7u8; 32];

    /// Pair and set a stream up; the sender and the answer to SETUP.
    async fn begin(
        port: u16,
    ) -> (
        Sender,
        evo_airplay::sender::Reply,
        Option<evo_airplay::sender::StreamPorts>,
    ) {
        let mut s = Sender::connect(addr(port), "3939").await.unwrap();
        s.fp_setup().await.unwrap();
        assert!(s.setup_event().await.unwrap().is_ok());
        let (reply, ports) = s.setup_stream(103, &KEY).await.unwrap();
        (s, reply, ports)
    }

    fn taken(r: &Rig) -> usize {
        r.opener.device.lock().unwrap().taken.len()
    }

    #[tokio::test]
    async fn a_stream_plays_through_the_device_and_the_capture_is_taken_out_after(
    ) {
        use crate::player::fake::Call;
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        let (mut s, reply, ports) = begin(e.port).await;
        assert_eq!(reply.code(), 200, "{}", reply.status);
        let ports = ports.expect("ports");
        // The player took the capture before the sender was told yes.
        assert!(
            r.player.calls().contains(&Call::Play(Tags::default())),
            "{:?}",
            r.player.calls()
        );
        assert_eq!(r.opener.live.load(Ordering::SeqCst), 1);
        eventually("the session is shown", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| matches!(g.status, Status::Session { .. }))
        })
        .await;

        let mut data = s.open_data(ports, &KEY).await.unwrap();
        for frame in evo_airplay::sender::parse_frames(FRAMES).iter().take(40) {
            data.send_frame(frame).await.unwrap();
        }
        s.set_metadata("A Song", "A Band", "A Disc").await.unwrap();
        s.set_volume(-15.0).await.unwrap();
        eventually("audio reaches the device", || taken(&r) > 20_000).await;
        eventually("the title and volume reach the player", || {
            r.player.calls().contains(&Call::Tags(Tags::from_metadata(
                Some("A Song"),
                Some("A Band"),
                Some("A Disc"),
            ))) && r.player.calls().contains(&Call::Volume(50))
        })
        .await;

        s.teardown().await.unwrap();
        eventually("the session is over", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| g.status == Status::Advertising)
        })
        .await;
        eventually("the capture was ended", || {
            r.player.calls().contains(&Call::End)
        })
        .await;
        eventually("the device is closed", || {
            r.opener.live.load(Ordering::SeqCst) == 0
        })
        .await;
    }

    #[tokio::test]
    async fn the_capture_is_out_of_the_player_before_the_session_is_reported_over(
    ) {
        let r = rig();
        // Ending the capture takes a moment, so only waiting for it can
        // have it done by the time the end is published.
        *r.player.end_delay.lock().unwrap() = Duration::from_millis(250);
        let announcer = Arc::new(CapturingAnnouncer::default());
        *announcer.player.lock().unwrap() = Some(r.player.clone());
        r.rt.attach_subject_publisher(announcer.clone())
            .await
            .unwrap();
        let e = r.rt.enable(None).await.unwrap();
        let (mut s, _, _) = begin(e.port).await;
        eventually("a session", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| matches!(g.status, Status::Session { .. }))
        })
        .await;
        s.teardown().await.unwrap();
        eventually("the end is published", || {
            announcer
                .ended_at
                .lock()
                .unwrap()
                .iter()
                .any(|(w, _)| w == "session")
                && announcer
                    .ended_at
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|(w, _)| w == "advertising")
        })
        .await;
        let seen = announcer.ended_at.lock().unwrap().clone();
        let over = seen.last().expect("the end was published");
        assert!(
            over.1,
            "the capture was out when the end was published: {seen:?}"
        );
    }

    #[tokio::test]
    async fn a_player_that_will_not_take_the_capture_refuses_the_stream() {
        let r = rig();
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Idle);
        let e = r.rt.enable(None).await.unwrap();
        let (_s, reply, ports) = begin(e.port).await;
        assert_eq!(reply.code(), 503, "{}", reply.status);
        assert!(ports.is_none());
        eventually("the device is closed again", || {
            r.opener.live.load(Ordering::SeqCst) == 0
        })
        .await;
        eventually("the reason is shown", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.status == Status::Degraded("playback_refused".into())
            })
        })
        .await;
        assert_eq!(taken(&r), 0, "nothing was played");
    }

    #[tokio::test]
    async fn a_player_busy_with_another_capture_refuses_the_stream_and_says_so()
    {
        let r = rig();
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Busy);
        let e = r.rt.enable(None).await.unwrap();
        let (_s, reply, ports) = begin(e.port).await;
        assert_eq!(reply.code(), 503, "{}", reply.status);
        assert!(ports.is_none());
        eventually("the device is closed again", || {
            r.opener.live.load(Ordering::SeqCst) == 0
        })
        .await;
        eventually("the block is named", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.status == Status::Degraded("capture_busy".into())
            })
        })
        .await;
        let env = r.rt.get_state().await;
        assert_eq!(env.state, "degraded");
        assert_eq!(env.reason.as_deref(), Some("capture_busy"));
        assert_eq!(taken(&r), 0, "nothing was played");
    }

    #[tokio::test]
    async fn a_refusal_for_another_capture_is_shown_for_a_while_and_then_no_more(
    ) {
        let r = rig();
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Busy);
        let e = r.rt.enable(None).await.unwrap();
        let (_s, _reply, _ports) = begin(e.port).await;
        eventually("the block is named", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.status == Status::Degraded("capture_busy".into())
            })
        })
        .await;
        // The player's answer does not change, and still the block is not
        // kept for ever: the next sender is judged afresh.
        eventually("the block is let go", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| g.status == Status::Advertising)
        })
        .await;
    }

    #[tokio::test]
    async fn a_second_refusal_keeps_the_block_shown_from_the_second() {
        let r = rig();
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Busy);
        let e = r.rt.enable(None).await.unwrap();
        let (_s, _reply, _ports) = begin(e.port).await;
        eventually("the block is named", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.status == Status::Degraded("capture_busy".into())
            })
        })
        .await;
        // A second sender is refused soon after, so the first refusal's timer
        // runs out while the second's block is still young: it must not
        // clear the block the second one just earned.
        let seen = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (_s2, _r2, _p2) = begin(e.port).await;
        tokio::time::sleep_until(seen + Duration::from_millis(450)).await;
        assert_eq!(
            r.rt.inner.lock().await.status,
            Status::Degraded("capture_busy".into()),
            "the first timer ran out at the latest 400 ms after the block was first seen; the second's has not"
        );
    }

    #[tokio::test]
    async fn a_stream_the_player_takes_after_a_busy_refusal_clears_the_block() {
        let r = rig();
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Busy);
        let e = r.rt.enable(None).await.unwrap();
        let (_s, _reply, _ports) = begin(e.port).await;
        eventually("the block is named", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.status == Status::Degraded("capture_busy".into())
            })
        })
        .await;
        *r.player.play_error.lock().unwrap() = None;
        let (_s2, reply, ports) = begin(e.port).await;
        assert_eq!(reply.code(), 200, "{}", reply.status);
        assert!(ports.is_some());
        eventually("the session is shown", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| matches!(g.status, Status::Session { .. }))
        })
        .await;
    }

    #[tokio::test]
    async fn a_device_that_cannot_be_opened_refuses_the_stream_without_asking_the_player(
    ) {
        use crate::player::fake::Call;
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        // It opened when the receiver came up; now something else holds it.
        *r.opener.fail.lock().unwrap() = Some("busy".into());
        let (_s, reply, _) = begin(e.port).await;
        assert_eq!(reply.code(), 503, "{}", reply.status);
        assert_eq!(r.player.count(|c| matches!(c, Call::Play(_))), 0);
        eventually("the reason is shown", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.status == Status::Degraded("loopback_unavailable".into())
            })
        })
        .await;
    }

    #[tokio::test]
    async fn a_good_stream_after_a_refused_one_clears_the_reason() {
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        *r.opener.fail.lock().unwrap() = Some("busy".into());
        let (_s, reply, _) = begin(e.port).await;
        assert_eq!(reply.code(), 503);
        *r.opener.fail.lock().unwrap() = None;
        let (mut s2, reply, _) = begin(e.port).await;
        assert_eq!(reply.code(), 200, "{}", reply.status);
        eventually("a session", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| matches!(g.status, Status::Session { .. }))
        })
        .await;
        s2.teardown().await.unwrap();
        eventually("advertising again", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| g.status == Status::Advertising)
        })
        .await;
    }

    #[tokio::test]
    async fn a_capture_the_player_took_away_ends_the_stream() {
        use crate::player::fake::Call;
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        let (mut s, _, _) = begin(e.port).await;
        eventually("a session", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| matches!(g.status, Status::Session { .. }))
        })
        .await;
        // The operator pressed stop: the player took the capture out.
        *r.player.tags_error.lock().unwrap() =
            Some(crate::player::PlayerError::Absent);
        eventually("the receiver ended the stream", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| g.status == Status::Advertising)
        })
        .await;
        assert!(s.is_closed().await, "the sender's connection is closed");
        eventually("the capture was ended", || {
            r.player.calls().contains(&Call::End)
        })
        .await;
        eventually("the device is closed", || {
            r.opener.live.load(Ordering::SeqCst) == 0
        })
        .await;
    }

    #[tokio::test]
    async fn a_device_that_fails_under_a_stream_ends_it_and_says_why() {
        let r = rig();
        r.opener
            .device
            .lock()
            .unwrap()
            .script
            .push_back(crate::sink::PcmError::Failed("gone".into()));
        let e = r.rt.enable(None).await.unwrap();
        let (s, _, ports) = begin(e.port).await;
        let mut data = s.open_data(ports.unwrap(), &KEY).await.unwrap();
        for frame in evo_airplay::sender::parse_frames(FRAMES).iter().take(10) {
            let _ = data.send_frame(frame).await;
        }
        eventually("the reason is shown once it is over", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.status == Status::Degraded("loopback_unavailable".into())
            })
        })
        .await;
    }

    #[tokio::test]
    async fn disabling_mid_stream_takes_the_capture_out_before_it_returns() {
        use crate::player::fake::Call;
        let r = rig();
        *r.player.end_delay.lock().unwrap() = Duration::from_millis(250);
        let e = r.rt.enable(None).await.unwrap();
        let (_s, reply, _) = begin(e.port).await;
        assert_eq!(reply.code(), 200);
        eventually("a session", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| matches!(g.status, Status::Session { .. }))
        })
        .await;
        let off = r.rt.disable().await.unwrap();
        assert_eq!(off.state, "disabled");
        assert!(
            r.player.calls().contains(&Call::End),
            "ended by the time disable returned"
        );
        eventually("the device is closed", || {
            r.opener.live.load(Ordering::SeqCst) == 0
        })
        .await;
    }

    #[tokio::test]
    async fn a_second_sender_is_refused_and_the_stream_is_undisturbed() {
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        let (_first, reply, _) = begin(e.port).await;
        assert_eq!(reply.code(), 200);
        let (_second, refused, ports) = begin(e.port).await;
        assert_eq!(refused.code(), 453, "{}", refused.status);
        assert!(ports.is_none());
        assert_eq!(
            r.opener.opened.load(Ordering::SeqCst),
            2,
            "one open to check the device at start, one for the stream"
        );
    }

    #[tokio::test]
    async fn a_password_is_required_when_set_and_is_never_shown() {
        let r = rig();
        let e = r.rt.enable(Some("sekrit-1".into())).await.unwrap();
        assert!(!e.open);
        assert!(Sender::connect(addr(e.port), "3939").await.is_err());
        assert!(Sender::connect(addr(e.port), "sekrit-1").await.is_ok());

        let json = String::from_utf8(
            r.rt.dispatch_verb("receiver.airplay.get_state", b"")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!json.contains("sekrit"), "the state shows the password");
        assert!(json.contains("\"open\":false"));
        let rec = r.adv.published.lock().unwrap()[0].clone();
        assert!(rec.raop_txt.iter().any(|t| t == "pw=true"));
        assert!(
            !format!("{rec:?}").contains("sekrit"),
            "the advertisement carries the password"
        );
        assert_eq!(
            state::load_password(r.creds.path()).as_deref(),
            Some("sekrit-1")
        );
    }

    #[tokio::test]
    async fn disabling_withdraws_ends_sessions_and_closes_every_socket() {
        let r = rig();
        let e = r.rt.enable(Some("sekrit-1".into())).await.unwrap();
        let mut sender =
            Sender::connect(addr(e.port), "sekrit-1").await.unwrap();
        let mut idle =
            tokio::net::TcpStream::connect(addr(e.port)).await.unwrap();

        let d = r.rt.disable().await.unwrap();
        assert_eq!(d.state, "disabled");
        assert!(!d.enabled);
        assert_eq!(live(&r), 0, "the registration is withdrawn");
        assert!(
            tokio::net::TcpStream::connect(addr(e.port)).await.is_err(),
            "the listener is closed"
        );
        let mut closed = false;
        for _ in 0..100 {
            if sender.is_closed().await {
                closed = true;
                break;
            }
        }
        assert!(closed, "the paired connection is closed");
        use tokio::io::AsyncReadExt;
        let mut byte = [0u8; 1];
        let read =
            tokio::time::timeout(Duration::from_secs(3), idle.read(&mut byte))
                .await
                .expect("the idle connection must close");
        assert!(matches!(read, Ok(0) | Err(_)));
        assert!(
            !state::load(r.state.path()).enabled,
            "the switch persists off"
        );
        assert_eq!(
            state::load_password(r.creds.path()),
            None,
            "a disabled receiver keeps no password"
        );
    }

    #[tokio::test]
    async fn enabling_twice_changes_nothing() {
        let r = rig();
        let a = r.rt.enable(None).await.unwrap();
        let b = r.rt.enable(None).await.unwrap();
        assert_eq!(a.port, b.port);
        assert_eq!(r.adv.published.lock().unwrap().len(), 1);
        assert_eq!(live(&r), 1);
    }

    #[tokio::test]
    async fn a_new_password_restarts_the_receiver_and_ends_the_session() {
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        let mut old = Sender::connect(addr(e.port), "3939").await.unwrap();
        let e2 = r.rt.enable(Some("newpass-9".into())).await.unwrap();
        assert!(!e2.open);
        let mut closed = false;
        for _ in 0..100 {
            if old.is_closed().await {
                closed = true;
                break;
            }
        }
        assert!(closed, "the old connection was ended by the restart");
        assert!(Sender::connect(addr(e2.port), "newpass-9").await.is_ok());
        assert_eq!(live(&r), 1, "one registration, the new one");
        assert_eq!(r.adv.published.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn enabling_without_a_password_clears_the_stored_one() {
        let r = rig();
        r.rt.enable(Some("sekrit-1".into())).await.unwrap();
        let e = r.rt.enable(None).await.unwrap();
        assert!(e.open);
        assert_eq!(state::load_password(r.creds.path()), None);
        assert!(Sender::connect(addr(e.port), "3939").await.is_ok());
    }

    #[tokio::test]
    async fn a_missing_mdns_daemon_degrades_closes_the_listener_and_retries() {
        // A port known to be free, so the closing of the listener is visible.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let r = rig_with(port);
        r.adv.fail.store(true, Ordering::SeqCst);
        let e = r.rt.enable(None).await.unwrap();
        assert_eq!(e.state, "degraded");
        assert_eq!(e.reason.as_deref(), Some("avahi_unavailable"));
        assert!(e.enabled, "the operator's switch stays on");
        assert_eq!(live(&r), 0);
        assert!(
            std::net::TcpListener::bind(("0.0.0.0", port)).is_ok(),
            "nothing is left listening"
        );

        // The daemon comes back; the retry registers the device.
        r.adv.fail.store(false, Ordering::SeqCst);
        eventually("the retry registers the device", || {
            r.adv.live.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(r.rt.get_state().await.state, "advertising");
    }

    #[tokio::test]
    async fn a_busy_port_falls_back_to_another_and_is_not_an_error() {
        let squatter = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let busy = squatter.local_addr().unwrap().port();
        let r = rig_with(busy);
        let e = r.rt.enable(None).await.unwrap();
        assert_eq!(e.state, "advertising");
        assert_ne!(e.port, busy);
        assert_ne!(e.port, 0);
    }

    #[tokio::test]
    async fn the_switch_the_port_and_the_password_survive_a_restart() {
        let r = rig();
        let e = r.rt.enable(Some("sekrit-1".into())).await.unwrap();
        r.rt.shutdown().await;
        assert_eq!(live(&r), 0, "shutdown withdraws");

        let adv = Arc::new(FakeAdvertiser::default());
        let again = Arc::new(ReceiverRuntime::open(
            r.state.path(),
            r.creds.path(),
            cfg(0),
            adv.clone(),
            Audio::new(r.player.clone(), r.opener.clone()),
        ));
        again.reconcile_on_load().await;
        let e2 = again.get_state().await;
        assert_eq!(e2.state, "advertising");
        assert!(!e2.open, "the password came back");
        assert_eq!(
            e2.port, e.port,
            "the same port, so remembered senders find it"
        );
        assert!(Sender::connect(addr(e2.port), "sekrit-1").await.is_ok());
    }

    #[tokio::test]
    async fn a_disabled_receiver_stays_disabled_after_a_restart() {
        let r = rig();
        r.rt.enable(None).await.unwrap();
        r.rt.disable().await.unwrap();
        let adv = Arc::new(FakeAdvertiser::default());
        let again = Arc::new(ReceiverRuntime::open(
            r.state.path(),
            r.creds.path(),
            cfg(0),
            adv.clone(),
            Audio::new(r.player.clone(), r.opener.clone()),
        ));
        again.reconcile_on_load().await;
        assert_eq!(again.get_state().await.state, "disabled");
        assert_eq!(adv.live.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn session_events_move_the_state_and_it_is_published() {
        let r = rig();
        let announcer = Arc::new(CapturingAnnouncer::default());
        r.rt.attach_subject_publisher(announcer.clone())
            .await
            .unwrap();
        assert_eq!(announcer.announces.lock().unwrap().len(), 1);
        r.rt.enable(None).await.unwrap();

        r.rt.on_event(Event::SessionStarted {
            rate: 44_100,
            channels: 2,
            peer: "::ffff:192.168.1.10".parse().unwrap(),
            peer_scope: 0,
        })
        .await;
        let e = r.rt.get_state().await;
        assert_eq!(e.state, "session");
        assert_eq!(e.session.as_ref().unwrap().peer, "192.168.1.10");

        r.rt.on_event(Event::SessionEnded).await;
        assert_eq!(r.rt.get_state().await.state, "advertising");

        let updates = announcer.updates.lock().unwrap().clone();
        let words: Vec<&str> = updates
            .iter()
            .filter_map(|u| u.get("state").and_then(|s| s.as_str()))
            .collect();
        assert_eq!(words, vec!["advertising", "session", "advertising"]);
        assert!(
            !updates.iter().any(|u| u.to_string().contains("sekrit")),
            "the subject never carries a password"
        );
    }

    #[tokio::test]
    async fn the_verbs_answer_and_refuse_payloads_without_echoing_them() {
        let r = rig();
        let get =
            r.rt.dispatch_verb("receiver.airplay.get_state", b"")
                .await
                .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&get).unwrap();
        assert_eq!(v["v"], 1);
        assert_eq!(v["state"]["state"], "disabled");

        let secret = "pw\u{7}sekrit-bell";
        let too_long = "x".repeat(129);
        for bad in [
            serde_json::json!({"v": 1, "password": secret}).to_string(),
            serde_json::json!({"v": 1, "password": ""}).to_string(),
            serde_json::json!({"v": 1, "password": too_long}).to_string(),
            serde_json::json!({"v": 2, "password": "fine-pass"}).to_string(),
            "not json at all".to_string(),
            // Cut off mid-way, so it will not parse, with a password in it.
            "{\"v\":1,\"password\":\"sekrit-truncated\"".to_string(),
            serde_json::json!({"password": 12345}).to_string(),
        ] {
            let err =
                r.rt.dispatch_verb("receiver.airplay.enable", bad.as_bytes())
                    .await
                    .expect_err(&bad);
            assert!(matches!(err, VerbError::Invalid(_)), "{bad}: {err}");
            let text = err.to_string();
            assert!(
                !text.contains("sekrit") && !text.contains("fine-pass"),
                "an error repeated the payload: {text}"
            );
        }
        assert_eq!(
            r.rt.get_state().await.state,
            "disabled",
            "a refusal changes nothing"
        );

        let ok =
            r.rt.dispatch_verb(
                "receiver.airplay.enable",
                br#"{"v":1,"password":"fine-pass"}"#,
            )
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&ok).unwrap();
        assert_eq!(v["state"]["open"], false);
        assert!(matches!(
            r.rt.dispatch_verb("receiver.airplay.nope", b"").await,
            Err(VerbError::Unknown(_))
        ));
    }

    #[test]
    fn every_receiver_is_built_with_the_local_network_gate() {
        let gate = receiver_gate();
        assert!(!gate.accept_peer("8.8.8.8".parse().unwrap()));
        assert!(!gate.accept_peer("2001:db8::1".parse().unwrap()));
        assert!(gate.accept_peer("192.168.1.10".parse().unwrap()));
        assert!(gate.accept_peer("::ffff:10.0.0.7".parse().unwrap()));
    }

    // ----- slice 4: what the receiver does when things go wrong -----

    use crate::mdns::Loss;

    fn status_is(r: &Rig, want: Status) -> bool {
        r.rt.inner.try_lock().is_ok_and(|g| g.status == want)
    }

    #[tokio::test]
    async fn a_device_that_does_not_open_at_enable_is_not_advertised_and_is_retried(
    ) {
        let r = rig();
        *r.opener.fail.lock().unwrap() = Some("no loopback".into());
        let e = r.rt.enable(None).await.unwrap();
        assert_eq!(e.state, "degraded");
        assert_eq!(e.reason.as_deref(), Some("loopback_unavailable"));
        assert_eq!(live(&r), 0, "nothing is advertised that cannot be played");
        let port = r.rt.get_state().await.port;
        assert!(
            port == 0
                || tokio::net::TcpStream::connect(addr(port)).await.is_err(),
            "and no listener is left open"
        );
        // The device appears; the retry brings the receiver up by itself.
        *r.opener.fail.lock().unwrap() = None;
        eventually("it advertises", || status_is(&r, Status::Advertising))
            .await;
        assert_eq!(live(&r), 1);
    }

    #[tokio::test]
    async fn a_name_another_device_took_is_replaced_by_the_next_and_shown() {
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        assert_eq!(e.friendly_name, "Test receiver");
        r.adv.lose(Loss::Collision);
        eventually("it moves to the second name", || {
            r.adv
                .newest()
                .is_some_and(|p| p.airplay_name == "Test receiver #2")
        })
        .await;
        let second = r.adv.newest().unwrap();
        assert!(
            second.raop_name.ends_with("@Test receiver #2"),
            "both services take the same name: {second:?}"
        );
        eventually("advertising again", || status_is(&r, Status::Advertising))
            .await;
        assert_eq!(r.rt.get_state().await.friendly_name, "Test receiver #2");
        assert_eq!(live(&r), 1, "one registration stands, not two");
        // And again.
        r.adv.lose(Loss::Collision);
        eventually("the third name", || {
            r.adv
                .newest()
                .is_some_and(|p| p.airplay_name == "Test receiver #3")
        })
        .await;
        // Disabled and enabled again, the base name is tried first.
        r.rt.disable().await.unwrap();
        r.rt.enable(None).await.unwrap();
        assert_eq!(r.rt.get_state().await.friendly_name, "Test receiver");
    }

    #[tokio::test]
    async fn when_no_name_is_free_the_receiver_says_so_and_tries_the_first_again(
    ) {
        let r = rig();
        r.rt.enable(None).await.unwrap();
        for n in 2..=MAX_NAME_ATTEMPTS + 1 {
            r.adv.lose(Loss::Collision);
            let want = format!("Test receiver #{n}");
            eventually("the next name", || {
                r.adv.newest().is_some_and(|p| p.airplay_name == want)
                    && status_is(&r, Status::Advertising)
            })
            .await;
        }
        r.adv.lose(Loss::Collision);
        eventually("it gives up and says why", || {
            status_is(&r, Status::Degraded("name_unavailable".into()))
        })
        .await;
        assert_eq!(live(&r), 0);
        eventually("it tries the first name again", || {
            status_is(&r, Status::Advertising)
        })
        .await;
        assert_eq!(r.rt.get_state().await.friendly_name, "Test receiver");
    }

    #[tokio::test]
    async fn the_mdns_daemon_going_away_closes_the_listener_and_the_receiver_registers_again_when_it_is_back(
    ) {
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        r.adv.fail.store(true, Ordering::SeqCst);
        r.adv.lose(Loss::DaemonGone);
        eventually("degraded, nothing left open", || {
            status_is(&r, Status::Degraded("avahi_unavailable".into()))
                && live(&r) == 0
        })
        .await;
        assert!(
            tokio::net::TcpStream::connect(addr(e.port)).await.is_err(),
            "the listener is closed while nothing is advertised"
        );
        r.adv.fail.store(false, Ordering::SeqCst);
        eventually("registered again", || status_is(&r, Status::Advertising))
            .await;
        assert_eq!(live(&r), 1);
    }

    #[tokio::test]
    async fn a_loss_reported_for_an_earlier_registration_changes_nothing() {
        let r = rig();
        r.rt.enable(None).await.unwrap();
        r.adv.lose(Loss::Collision);
        eventually("second name", || {
            r.adv
                .newest()
                .is_some_and(|p| p.airplay_name.ends_with("#2"))
        })
        .await;
        eventually("advertising", || status_is(&r, Status::Advertising)).await;
        // A disabled receiver does not start again for a late loss.
        r.rt.disable().await.unwrap();
        r.adv.lose(Loss::Collision);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(r.rt.get_state().await.state, "disabled");
        assert_eq!(live(&r), 0);
    }

    #[tokio::test]
    async fn a_capture_left_in_the_player_by_an_earlier_receiver_is_taken_out_at_start(
    ) {
        use crate::player::fake::Call;
        let r = rig();
        r.rt.enable(None).await.unwrap();
        assert_eq!(
            r.player.calls().first(),
            Some(&Call::End),
            "before anything else: {:?}",
            r.player.calls()
        );
    }

    #[tokio::test]
    async fn a_player_not_up_yet_is_asked_again_until_it_answers() {
        use crate::player::fake::Call;
        let r = rig();
        *r.player.end_error.lock().unwrap() =
            Some(crate::player::PlayerError::Unavailable("not up".into()));
        r.rt.enable(None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let asked = r.player.count(|c| *c == Call::End);
        assert!(asked >= 2, "asked again: {asked}");
        *r.player.end_error.lock().unwrap() = None;
        eventually("it stops asking once answered", || {
            let n = r.player.count(|c| *c == Call::End);
            std::thread::sleep(Duration::from_millis(200));
            n == r.player.count(|c| *c == Call::End)
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_clears_when_its_cause_goes() {
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        *r.player.play_error.lock().unwrap() =
            Some(crate::player::PlayerError::Unavailable("away".into()));
        let (_s, reply, _) = begin(e.port).await;
        assert_eq!(reply.code(), 503);
        eventually("degraded", || {
            status_is(&r, Status::Degraded("playback_refused".into()))
        })
        .await;
        // The player is back: the receiver stops saying so without a stream.
        *r.player.play_error.lock().unwrap() = None;
        eventually("healthy again", || status_is(&r, Status::Advertising))
            .await;
    }
    #[tokio::test]
    async fn a_late_loss_for_a_registration_that_was_replaced_changes_nothing()
    {
        let r = rig();
        r.rt.enable(None).await.unwrap();
        r.rt.disable().await.unwrap();
        r.rt.enable(None).await.unwrap();
        let published = r.adv.published.lock().unwrap().len();
        // The first registration's loss arrives after the second stands.
        r.adv.lose_nth(0, Loss::Collision);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(r.adv.published.lock().unwrap().len(), published);
        assert_eq!(r.rt.get_state().await.friendly_name, "Test receiver");
        assert_eq!(live(&r), 1);
    }

    // ----- the sender's player and remote control -----

    const DACP_ID: &str = "1E2A4F0C8B97CC33";
    const ACTIVE_REMOTE: &str = "1986535575";

    /// A JPEG-looking cover of `n` filler bytes.
    fn jpeg(n: usize) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
        v.extend(std::iter::repeat(0x5A).take(n));
        v
    }

    /// Begin a stream and wait until the session is shown.
    async fn streaming(r: &Rig, remote: bool) -> Sender {
        let e = r.rt.enable(None).await.unwrap();
        let (mut s, reply, _) = begin(e.port).await;
        assert_eq!(reply.code(), 200, "{}", reply.status);
        if remote {
            s.set_remote(DACP_ID, ACTIVE_REMOTE);
            // any request carries the headers
            s.set_volume(-20.0).await.unwrap();
        }
        eventually("a session", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| matches!(g.status, Status::Session { .. }))
        })
        .await;
        s
    }

    async fn remote_of(r: &Rig) -> serde_json::Value {
        serde_json::to_value(r.rt.get_state().await).unwrap()["remote"].clone()
    }

    async fn call(
        r: &Rig,
        verb: &str,
        body: &str,
    ) -> Result<serde_json::Value, VerbError> {
        let out = r.rt.dispatch_verb(verb, body.as_bytes()).await?;
        Ok(serde_json::from_slice(&out).unwrap())
    }

    #[tokio::test]
    async fn a_streaming_sender_and_its_player_are_shown() {
        let r = rig();
        let e = r.rt.enable(None).await.unwrap();
        assert!(serde_json::to_value(&e).unwrap().get("remote").is_none());
        let mut s = streaming(&r, true).await;
        s.set_metadata("A Song", "A Band", "A Disc").await.unwrap();
        // 5 s into a 200 s track, at 44.1 kHz
        s.set_progress(0, 5 * 44_100, 200 * 44_100).await.unwrap();
        eventually("the player is shown", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote.as_ref().is_some_and(|x| {
                    x.duration_ms == Some(200_000)
                        && x.tags.title.as_deref() == Some("A Song")
                })
            })
        })
        .await;
        let rem = remote_of(&r).await;
        assert_eq!(rem["device"]["address"], "127.0.0.1");
        assert_eq!(rem["player"]["status"], "playing");
        assert_eq!(rem["player"]["controllable"], true);
        assert_eq!(rem["player"]["browsable"], false);
        assert_eq!(rem["player"]["track"]["title"], "A Song");
        assert_eq!(rem["player"]["track"]["artist"], "A Band");
        assert_eq!(rem["player"]["track"]["album"], "A Disc");
        assert_eq!(rem["player"]["track"]["duration_ms"], 200_000);
        assert!(rem["player"]["position_ms"].as_u64().is_some());
        // the session over, there is no remote
        s.teardown().await.unwrap();
        eventually("the session is over", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| g.status == Status::Advertising)
        })
        .await;
        assert!(remote_of(&r).await.is_null());
    }

    #[tokio::test]
    async fn another_title_ends_the_last_tracks_position_everywhere_it_is_kept()
    {
        use crate::player::fake::Call;
        let r = rig();
        let mut s = streaming(&r, true).await;
        s.set_metadata("First", "A Band", "A Disc").await.unwrap();
        s.set_progress(0, 5 * 44_100, 200 * 44_100).await.unwrap();
        eventually("the first track's length is shown", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote.as_ref().is_some_and(|x| {
                    x.duration_ms == Some(200_000)
                        && x.tags.title.as_deref() == Some("First")
                })
            })
        })
        .await;
        // the same title again, as a sender does: nothing changes
        s.set_metadata("First", "A Band", "A Disc").await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            remote_of(&r).await["player"]["track"]["duration_ms"],
            200_000
        );

        // another track
        s.set_metadata("Second", "A Band", "A Disc").await.unwrap();
        eventually("the second title is shown, with no length", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote.as_ref().is_some_and(|x| {
                    x.tags.title.as_deref() == Some("Second")
                        && x.duration_ms.is_none()
                        && x.elapsed_ms.is_none()
                })
            })
        })
        .await;
        let rem = remote_of(&r).await;
        assert_eq!(rem["player"]["track"]["title"], "Second");
        assert!(rem["player"]["track"]["duration_ms"].is_null(), "{rem}");
        assert!(rem["player"]["position_ms"].is_null(), "{rem}");
        // and the player is not told the old position again
        let at_change =
            r.player.count(|c| matches!(c, Call::Progress(_, 200_000)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            r.player.count(|c| matches!(c, Call::Progress(_, 200_000))),
            at_change,
            "the first track's position is not restated for the second"
        );
        // a seek is bounded by a length the sender has named for this track,
        // and by none it has not
        assert!(call(
            &r,
            "receiver.airplay.seek",
            r#"{"v":1,"position_ms":999999}"#
        )
        .await
        .is_ok());

        // the position of the second track arrives after its title: kept
        s.set_progress(0, 44_100, 180 * 44_100).await.unwrap();
        eventually("the second track's length is shown and restated", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote
                    .as_ref()
                    .is_some_and(|x| x.duration_ms == Some(180_000))
            }) && r.player.count(|c| *c == Call::Progress(1_000, 180_000)) >= 3
        })
        .await;
    }

    #[tokio::test]
    async fn the_first_title_keeps_a_length_named_before_it() {
        let r = rig();
        let mut s = streaming(&r, true).await;
        s.set_progress(0, 5 * 44_100, 200 * 44_100).await.unwrap();
        eventually("the length is shown", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote
                    .as_ref()
                    .is_some_and(|x| x.duration_ms == Some(200_000))
            })
        })
        .await;
        s.set_metadata("First", "A Band", "A Disc").await.unwrap();
        eventually("the title is shown", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote
                    .as_ref()
                    .is_some_and(|x| x.tags.title.as_deref() == Some("First"))
            })
        })
        .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let rem = remote_of(&r).await;
        assert_eq!(rem["player"]["track"]["duration_ms"], 200_000, "{rem}");
    }

    #[tokio::test]
    async fn a_sender_with_no_remote_control_is_streaming_and_not_controllable()
    {
        let r = rig();
        let mut s = streaming(&r, false).await;
        s.set_metadata("T", "A", "B").await.unwrap();
        eventually("the track is shown", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote
                    .as_ref()
                    .is_some_and(|x| x.tags.title.as_deref() == Some("T"))
            })
        })
        .await;
        assert_eq!(remote_of(&r).await["player"]["controllable"], false);
        for (verb, body) in [
            ("receiver.airplay.control", r#"{"v":1,"action":"pause"}"#),
            ("receiver.airplay.seek", r#"{"v":1,"position_ms":1000}"#),
        ] {
            assert!(matches!(
                call(&r, verb, body).await,
                Err(VerbError::Invalid(_))
            ));
        }
        assert!(r.dacp.asked().is_empty(), "nothing was sent");
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn a_pause_the_sender_makes_is_shown() {
        let r = rig();
        let mut s = streaming(&r, true).await;
        s.set_rate(0, 0).await.unwrap();
        eventually("paused", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| g.remote.as_ref().is_some_and(|x| x.paused))
        })
        .await;
        assert_eq!(remote_of(&r).await["player"]["status"], "paused");
        s.set_rate(1, 0).await.unwrap();
        eventually("playing again", || {
            r.rt.inner
                .try_lock()
                .is_ok_and(|g| g.remote.as_ref().is_some_and(|x| !x.paused))
        })
        .await;
        assert_eq!(remote_of(&r).await["player"]["status"], "playing");
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn the_player_is_told_where_the_sender_is_and_told_again_while_it_stands(
    ) {
        use crate::player::fake::Call;
        let r = rig();
        let mut s = streaming(&r, true).await;
        s.set_progress(0, 5 * 44_100, 200 * 44_100).await.unwrap();
        eventually("the player is told", || {
            r.player.calls().contains(&Call::Progress(5_000, 200_000))
        })
        .await;
        let n = r
            .player
            .count(|c| matches!(c, Call::Progress(5_000, 200_000)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            r.player
                .count(|c| matches!(c, Call::Progress(5_000, 200_000)))
                > n,
            "restated at every check, so a pause does not let it go stale"
        );
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn a_track_with_no_length_is_not_a_position() {
        use crate::player::fake::Call;
        let r = rig();
        let mut s = streaming(&r, true).await;
        // end == start: the sender has not said how long the track is
        s.set_progress(1000, 1000 + 44_100, 1000).await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !r.player
                .calls()
                .iter()
                .any(|c| matches!(c, Call::Progress(..))),
            "{:?}",
            r.player.calls()
        );
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn a_cover_the_sender_supplies_is_stored_and_named_to_the_player() {
        use crate::player::fake::Call;
        let r = rig();
        let mut s = streaming(&r, true).await;
        s.set_metadata("A Song", "A Band", "A Disc").await.unwrap();
        let image = jpeg(5000);
        let hash = cover_hash(&image);
        assert_eq!(hash.len(), 64);
        s.set_artwork("image/jpeg", &image).await.unwrap();
        eventually("the cover is named to the player", || {
            r.player.calls().iter().any(|c| {
                matches!(c,
                Call::Tags(t) if t.artwork.as_deref() == Some(hash.as_str())
                    && t.title.as_deref() == Some("A Song"))
            })
        })
        .await;
        // it is in the cache, under the name of its own bytes
        assert_eq!(r.assets.held.lock().unwrap().get(&hash), Some(&image));
        // a new statement about the track keeps the cover
        s.set_metadata("Next Song", "A Band", "A Disc")
            .await
            .unwrap();
        eventually("the new title carries the cover", || {
            r.player.calls().iter().any(|c| {
                matches!(c,
                Call::Tags(t) if t.artwork.as_deref() == Some(hash.as_str())
                    && t.title.as_deref() == Some("Next Song"))
            })
        })
        .await;
        // the sender clears it
        s.set_artwork("image/none", b"").await.unwrap();
        eventually("the cover is cleared", || {
            r.player.calls().iter().rev().take(3).any(|c| {
                matches!(c,
                Call::Tags(t) if t.artwork.is_none()
                    && t.title.as_deref() == Some("Next Song"))
            })
        })
        .await;
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn a_png_is_a_cover_and_nothing_else_that_calls_itself_one_is() {
        use crate::player::fake::Call;
        let r = rig();
        let mut s = streaming(&r, true).await;
        let png = [
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A][..],
            &[1; 64],
        ]
        .concat();
        s.set_artwork("image/png", &png).await.unwrap();
        let hash = cover_hash(&png);
        eventually("the png is named", || {
            r.player.calls().iter().any(|c| {
                matches!(c,
                Call::Tags(t) if t.artwork.as_deref() == Some(hash.as_str()))
            })
        })
        .await;
        let held = r.assets.held.lock().unwrap().len();
        // not an image in spite of its name, too large, and text
        for (ct, body) in [
            ("image/jpeg", b"<html>not an image</html>".to_vec()),
            ("image/jpeg", jpeg(COVER_MAX)),
            ("image/png", b"\x89PNG".to_vec()),
        ] {
            s.set_artwork(ct, &body).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            r.assets.held.lock().unwrap().len(),
            held,
            "nothing more was stored"
        );
        // and each of those left the cover as the sender then stated it:
        // none
        assert!(
            r.player.calls().iter().rev().take(3).any(|c| matches!(c,
                Call::Tags(t) if t.artwork.is_none())),
            "{:?}",
            r.player.calls()
        );
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn without_an_asset_cache_a_cover_is_ignored_and_the_stream_goes_on()
    {
        use crate::player::fake::Call;
        let state = tempfile::tempdir().unwrap();
        let creds = tempfile::tempdir().unwrap();
        let player = crate::player::fake::FakePlayer::new();
        let rt = Arc::new(ReceiverRuntime::open(
            state.path(),
            creds.path(),
            cfg(0),
            Arc::new(FakeAdvertiser::default()),
            Audio::new(
                player.clone(),
                Arc::new(crate::sink::fake::FakeOpener::default()),
            ),
        ));
        let e = rt.enable(None).await.unwrap();
        let (mut s, _, _) = begin(e.port).await;
        s.set_metadata("T", "A", "B").await.unwrap();
        s.set_artwork("image/jpeg", &jpeg(100)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(player.calls().iter().any(|c| matches!(c,
            Call::Tags(t) if t.title.as_deref() == Some("T"))));
        assert!(!player.calls().iter().any(|c| matches!(c,
            Call::Tags(t) if t.artwork.is_some())));
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn each_command_reaches_the_senders_remote_control() {
        let r = rig();
        let mut s = streaming(&r, true).await;
        for (word, want) in [
            ("play", "Play"),
            ("pause", "Pause"),
            ("stop", "Stop"),
            ("next", "Next"),
            ("previous", "Previous"),
        ] {
            eventually("the sender's remote is known", || {
                r.rt.inner.try_lock().is_ok_and(|g| {
                    g.remote.as_ref().is_some_and(|x| x.identity.is_some())
                })
            })
            .await;
            let j = call(
                &r,
                "receiver.airplay.control",
                &format!(r#"{{"v":1,"action":"{word}"}}"#),
            )
            .await
            .unwrap();
            assert_eq!(j["v"], 1);
            assert_eq!(j["state"]["remote"]["device"]["address"], "127.0.0.1");
            assert_eq!(
                r.dacp.asked().last().map(String::as_str),
                Some(
                    format!("{want} 127.0.0.1 {DACP_ID}/{ACTIVE_REMOTE}")
                        .as_str()
                )
            );
        }
        assert_eq!(r.dacp.asked().len(), 5);
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn a_sender_on_a_link_local_address_is_called_on_its_interface() {
        let r = rig();
        r.rt.enable(None).await.unwrap();
        r.rt.on_event(Event::SessionStarted {
            rate: 44_100,
            channels: 2,
            peer: "fe80::8b1:66a7:b769:b7ef".parse().unwrap(),
            peer_scope: 3,
        })
        .await;
        r.rt.on_event(Event::Remote {
            dacp_id: DACP_ID.into(),
            active_remote: ACTIVE_REMOTE.into(),
        })
        .await;
        let j = call(
            &r,
            "receiver.airplay.control",
            r#"{"v":1,"action":"pause"}"#,
        )
        .await
        .unwrap();
        // the envelope names the sender by its address, as it always did
        assert_eq!(
            j["state"]["remote"]["device"]["address"],
            "fe80::8b1:66a7:b769:b7ef"
        );
        // and the remote control is called with the interface as well
        assert_eq!(
            r.dacp.asked(),
            vec![format!(
                "Pause fe80::8b1:66a7:b769:b7ef%3 {DACP_ID}/{ACTIVE_REMOTE}"
            )]
        );
    }

    #[tokio::test]
    async fn a_seek_is_an_absolute_position_inside_the_track() {
        let r = rig();
        let mut s = streaming(&r, true).await;
        eventually("the sender's remote is known", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote.as_ref().is_some_and(|x| x.identity.is_some())
            })
        })
        .await;
        // no length known yet: any position within seven days goes
        call(
            &r,
            "receiver.airplay.seek",
            r#"{"v":1,"position_ms":61500}"#,
        )
        .await
        .unwrap();
        assert_eq!(
            r.dacp.asked().last().map(String::as_str),
            Some(
                format!("seek 61500 127.0.0.1 {DACP_ID}/{ACTIVE_REMOTE}")
                    .as_str()
            )
        );
        s.set_progress(0, 5 * 44_100, 200 * 44_100).await.unwrap();
        eventually("the length is known", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote
                    .as_ref()
                    .is_some_and(|x| x.duration_ms == Some(200_000))
            })
        })
        .await;
        call(
            &r,
            "receiver.airplay.seek",
            r#"{"v":1,"position_ms":200000}"#,
        )
        .await
        .unwrap();
        let n = r.dacp.asked().len();
        for bad in [
            r#"{"v":1,"position_ms":200001}"#,
            r#"{"v":1,"position_ms":604800001}"#,
            r#"{"v":1,"position_ms":-1}"#,
            r#"{"v":1,"position_ms":"soon"}"#,
            r#"{"v":1}"#,
            r#"{"v":2,"position_ms":10}"#,
            "",
        ] {
            assert!(
                matches!(
                    call(&r, "receiver.airplay.seek", bad).await,
                    Err(VerbError::Invalid(_))
                ),
                "{bad}"
            );
        }
        assert_eq!(r.dacp.asked().len(), n, "nothing more was sent");
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn the_verbs_refuse_with_nobody_streaming_and_bad_payloads_are_not_echoed(
    ) {
        let r = rig();
        r.rt.enable(None).await.unwrap();
        for (verb, body) in [
            ("receiver.airplay.control", r#"{"v":1,"action":"play"}"#),
            ("receiver.airplay.seek", r#"{"v":1,"position_ms":10}"#),
        ] {
            assert!(matches!(
                call(&r, verb, body).await,
                Err(VerbError::Invalid(_))
            ));
        }
        let mut s = streaming(&r, true).await;
        eventually("the sender's remote is known", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote.as_ref().is_some_and(|x| x.identity.is_some())
            })
        })
        .await;
        for bad in [
            r#"{"v":1,"action":"rm -rf SECRETWORD"}"#,
            r#"{"v":1}"#,
            r#"{"v":1,"action":"seek"}"#,
            r#"{"v":1,"action":"PLAY"}"#,
            r#"{"v":1,"action":"playpause"}"#,
            r#"{"v":2,"action":"play"}"#,
            "not json SECRETWORD",
            "",
        ] {
            match call(&r, "receiver.airplay.control", bad).await {
                Err(VerbError::Invalid(t)) => {
                    assert!(!t.contains("SECRETWORD"), "{t}")
                }
                other => panic!("{bad}: {other:?}"),
            }
        }
        assert!(r.dacp.asked().is_empty());
        s.teardown().await.unwrap();
    }

    #[tokio::test]
    async fn a_remote_control_that_cannot_be_reached_is_a_retry_and_one_on_another_host_a_refusal(
    ) {
        let r = rig();
        let mut s = streaming(&r, true).await;
        eventually("the sender's remote is known", || {
            r.rt.inner.try_lock().is_ok_and(|g| {
                g.remote.as_ref().is_some_and(|x| x.identity.is_some())
            })
        })
        .await;
        for e in [
            DacpError::NotFound,
            DacpError::Unreachable("away".into()),
            DacpError::Refused(404),
        ] {
            *r.dacp.fail.lock().unwrap() = Some(e);
            assert!(matches!(
                call(
                    &r,
                    "receiver.airplay.control",
                    r#"{"v":1,"action":"play"}"#
                )
                .await,
                Err(VerbError::Remote(_))
            ));
        }
        *r.dacp.fail.lock().unwrap() = Some(DacpError::WrongHost);
        assert!(matches!(
            call(&r, "receiver.airplay.control", r#"{"v":1,"action":"play"}"#)
                .await,
            Err(VerbError::Invalid(_))
        ));
        // the stream is untouched by any of it
        assert!(matches!(r.rt.get_state().await.state, "session"));
        s.teardown().await.unwrap();
    }
}
