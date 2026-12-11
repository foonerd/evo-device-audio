// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The host Bluetooth stack over the system message bus.
//!
//! One connection to the bus. Over it the plugin reads and sets the adapter's
//! flags, registers an A2DP sink endpoint and a pairing agent as objects of
//! its own, lists and removes devices, and listens for changes. The
//! registrations belong to the bus connection: if the plugin dies they vanish
//! with it, so nothing stale is left in the stack.
//!
//! The endpoint lets a source connect and configure a stream. The stream's
//! transport is taken only when the session layer asks for it, after
//! everything that can refuse has agreed; it is handed over as a
//! non-blocking socket and given back when the stream ends.
//!
//! The stack makes the adapter pairable whenever a default agent is
//! registered. So the agent is registered for a pairing window and only for
//! one: outside it there is no agent, hence no way to pair, whatever else is
//! going on. A paired device is marked trusted so the stack authorises its
//! audio later without asking one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, Connection, MatchRule, MessageStream};

use crate::bluez::{
    device_of_transport, AdapterInfo, Bluez, BrowseItem, BtError, Connector,
    DeviceInfo, Event, ItemKind, Listing, PlayStatus, PlayerCommand,
    PlayerInfo, RemoteInfo, TrackInfo, Transport, TransportState, LIST_MAX,
    SBC_CAPABILITIES, SINK_UUID, VOLUME_MAX,
};
use crate::policy::{allow_pairing, allow_service, PairingGate};

const BLUEZ: &str = "org.bluez";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
const DEVICE_IFACE: &str = "org.bluez.Device1";
const TRANSPORT_IFACE: &str = "org.bluez.MediaTransport1";
const PLAYER_IFACE: &str = "org.bluez.MediaPlayer1";
const FOLDER_IFACE: &str = "org.bluez.MediaFolder1";
const ITEM_IFACE: &str = "org.bluez.MediaItem1";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const AGENT_PATH: &str = "/org/evoframework/bluetooth/agent";
const ENDPOINT_PATH: &str = "/org/evoframework/bluetooth/endpoint";

type Managed =
    HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

// ----- pure helpers -----

/// The device address in a stack object path
/// (`/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF`), if it is a device path.
pub(crate) fn address_of_path(path: &str) -> Option<String> {
    let last = path.rsplit('/').next()?;
    let hex = last.strip_prefix("dev_")?;
    let addr = hex.replace('_', ":");
    crate::policy::is_address(&addr).then_some(addr)
}

/// What the stack's error says, as one of ours.
pub(crate) fn classify(text: &str) -> BtError {
    let t = text.to_ascii_lowercase();
    if t.contains("rfkill") || t.contains("blocked") {
        BtError::Blocked
    } else if t.contains("serviceunknown")
        || t.contains("noreply")
        || t.contains("disconnected")
        || t.contains("not provided by any .service")
        || t.contains("timed out")
    {
        BtError::Unavailable(text.to_string())
    } else if t.contains("doesnotexist") || t.contains("does not exist") {
        BtError::NoAdapter
    } else {
        BtError::Refused(text.to_string())
    }
}

fn err(e: zbus::Error) -> BtError {
    classify(&e.to_string())
}

/// The configuration to ask for out of what a source offers: 44.1 kHz if it
/// can (the player's rate), the richest channel mode, 16 blocks, 8 subbands,
/// loudness allocation, and the highest bitpool up to ours. `None` when the
/// offer is not SBC or shares nothing with ours.
pub(crate) fn select_sbc_configuration(offer: &[u8]) -> Option<[u8; 4]> {
    let [o0, o1, omin, omax] = <[u8; 4]>::try_from(offer).ok()?;
    let [c0, c1, cmin, cmax] = SBC_CAPABILITIES;
    let (f, b) = (o0 & c0, o1 & c1);
    let freq = [0x20u8, 0x10].into_iter().find(|m| f & m != 0)?;
    let mode = [0x01u8, 0x02, 0x04, 0x08]
        .into_iter()
        .find(|m| f & m != 0)?;
    let blocks = [0x10u8, 0x20, 0x40, 0x80]
        .into_iter()
        .find(|m| b & m != 0)?;
    let sub = [0x04u8, 0x08].into_iter().find(|m| b & m != 0)?;
    let alloc = [0x01u8, 0x02].into_iter().find(|m| b & m != 0)?;
    let lo = omin.max(cmin);
    let hi = omax.min(cmax);
    if lo > hi {
        return None;
    }
    Some([freq | mode, blocks | sub | alloc, hi, hi])
}

fn string_prop(m: &HashMap<String, OwnedValue>, k: &str) -> Option<String> {
    m.get(k)?.downcast_ref::<&str>().ok().map(str::to_string)
}

fn bool_prop(m: &HashMap<String, OwnedValue>, k: &str) -> Option<bool> {
    m.get(k)?.downcast_ref::<bool>().ok()
}

fn u32_prop(m: &HashMap<String, OwnedValue>, k: &str) -> Option<u32> {
    m.get(k)?.downcast_ref::<u32>().ok()
}

fn adapter_from(m: &HashMap<String, OwnedValue>) -> AdapterInfo {
    AdapterInfo {
        address: string_prop(m, "Address").unwrap_or_default(),
        alias: string_prop(m, "Alias").unwrap_or_default(),
        powered: bool_prop(m, "Powered").unwrap_or(false),
        discoverable: bool_prop(m, "Discoverable").unwrap_or(false),
        pairable: bool_prop(m, "Pairable").unwrap_or(false),
        discoverable_timeout: u32_prop(m, "DiscoverableTimeout").unwrap_or(0),
        pairable_timeout: u32_prop(m, "PairableTimeout").unwrap_or(0),
    }
}

fn device_from(m: &HashMap<String, OwnedValue>) -> Option<DeviceInfo> {
    let address = string_prop(m, "Address")?;
    Some(DeviceInfo {
        name: string_prop(m, "Alias")
            .or_else(|| string_prop(m, "Name"))
            .unwrap_or_else(|| address.clone()),
        address,
        paired: bool_prop(m, "Paired").unwrap_or(false),
        connected: bool_prop(m, "Connected").unwrap_or(false),
    })
}

/// A number the stack sent as a 32-bit unsigned integer.
fn track_u32(m: &HashMap<String, OwnedValue>, k: &str) -> Option<u32> {
    u32_prop(m, k)
}

/// A phone's track, from the stack's dictionary. A field the phone did not
/// send is absent; a text with no characters in it counts as absent.
pub(crate) fn track_from(m: &HashMap<String, OwnedValue>) -> TrackInfo {
    let text = |k: &str| {
        string_prop(m, k)
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    };
    TrackInfo {
        title: text("Title"),
        artist: text("Artist"),
        album: text("Album"),
        duration_ms: track_u32(m, "Duration"),
        track_number: track_u32(m, "TrackNumber"),
        track_count: track_u32(m, "NumberOfTracks"),
    }
}

/// A phone's player, from the stack's properties of it. A status the stack
/// does not name is not a player the sink can describe: `None`.
pub(crate) fn player_from(
    m: &HashMap<String, OwnedValue>,
) -> Option<PlayerInfo> {
    let status = PlayStatus::parse(&string_prop(m, "Status")?)?;
    let track = m
        .get("Track")
        .and_then(|v| {
            <HashMap<String, OwnedValue>>::try_from(v.try_clone().ok()?).ok()
        })
        .map(|t| track_from(&t))
        .unwrap_or_default();
    Some(PlayerInfo {
        status,
        track,
        position_ms: u32_prop(m, "Position"),
        browsable: bool_prop(m, "Browsable").unwrap_or(false),
    })
}

/// A name from a phone's library as the sink shows it: control characters
/// dropped, the ends trimmed, cut at 256 characters. `None` when nothing
/// is left.
pub(crate) fn clean_name(text: &str) -> Option<String> {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.chars().take(256).collect())
}

/// A library entry from the stack's properties of it. An entry whose type
/// the sink does not show (a type the stack does not name) is left out.
pub(crate) fn item_from(
    path: &str,
    m: &HashMap<String, OwnedValue>,
) -> Option<BrowseItem> {
    let kind = ItemKind::parse(&string_prop(m, "Type")?)?;
    Some(BrowseItem {
        path: path.to_string(),
        name: string_prop(m, "Name")
            .and_then(|n| clean_name(&n))
            .unwrap_or_else(|| "(no name)".to_string()),
        kind,
        playable: bool_prop(m, "Playable").unwrap_or(kind == ItemKind::Audio),
    })
}

/// The transport to read or set a device's volume on: an active one first,
/// else the first by path; only one that carries a volume.
pub(crate) fn volume_transport(managed: &Managed, dev: &str) -> Option<String> {
    let mut found: Vec<(bool, &str)> = managed
        .iter()
        .filter(|(p, _)| {
            p.as_str()
                .strip_prefix(dev)
                .is_some_and(|rest| rest.starts_with('/'))
        })
        .filter_map(|(p, i)| {
            let t = i.get(TRANSPORT_IFACE)?;
            t.get("Volume")?.downcast_ref::<u16>().ok()?;
            let idle = string_prop(t, "State").as_deref() != Some("active");
            Some((idle, p.as_str()))
        })
        .collect();
    found.sort();
    found.first().map(|f| f.1.to_string())
}

/// A device's player and volume out of the stack's objects. `dev` is the
/// device's object path. With several players the one that is playing wins,
/// then the first by path; with several transports the one carrying a
/// volume, an active one first.
pub(crate) fn remote_from(managed: &Managed, dev: &str) -> RemoteInfo {
    let under = |p: &OwnedObjectPath| {
        p.as_str()
            .strip_prefix(dev)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    let mut players: Vec<(&str, PlayerInfo)> = managed
        .iter()
        .filter(|(p, _)| under(p))
        .filter_map(|(p, i)| {
            player_from(i.get(PLAYER_IFACE)?).map(|pl| (p.as_str(), pl))
        })
        .collect();
    players.sort_by(|a, b| {
        (a.1.status != PlayStatus::Playing, a.0)
            .cmp(&(b.1.status != PlayStatus::Playing, b.0))
    });
    let mut volumes: Vec<(bool, &str, u16)> = managed
        .iter()
        .filter(|(p, _)| under(p))
        .filter_map(|(p, i)| {
            let t = i.get(TRANSPORT_IFACE)?;
            let v = t.get("Volume")?.downcast_ref::<u16>().ok()?;
            let active = string_prop(t, "State").as_deref() != Some("active");
            Some((active, p.as_str(), v.min(VOLUME_MAX)))
        })
        .collect();
    volumes.sort();
    RemoteInfo {
        volume: volumes.first().map(|v| v.2),
        player: players.into_iter().next().map(|p| p.1),
    }
}

/// The path of a device's player: the one that is playing, else the first by
/// path.
pub(crate) fn player_path(managed: &Managed, dev: &str) -> Option<String> {
    let mut found: Vec<(bool, &str)> = managed
        .iter()
        .filter(|(p, _)| {
            p.as_str()
                .strip_prefix(dev)
                .is_some_and(|rest| rest.starts_with('/'))
        })
        .filter_map(|(p, i)| {
            let pl = player_from(i.get(PLAYER_IFACE)?)?;
            Some((pl.status != PlayStatus::Playing, p.as_str()))
        })
        .collect();
    found.sort();
    found.first().map(|f| f.1.to_string())
}

// ----- the objects the stack calls back -----

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
}

/// The pairing agent. It answers for the window: nothing is accepted while it
/// is closed.
struct Agent {
    gate: Arc<PairingGate>,
    conn: Connection,
}

impl Agent {
    async fn device_is_paired(&self, device: &ObjectPath<'_>) -> bool {
        let reply = self
            .conn
            .call_method(
                Some(BLUEZ),
                device.as_str(),
                Some(PROPS_IFACE),
                "Get",
                &(DEVICE_IFACE, "Paired"),
            )
            .await;
        let Ok(reply) = reply else { return false };
        let Ok(value) = reply.body().deserialize::<OwnedValue>() else {
            return false;
        };
        value.downcast_ref::<bool>().unwrap_or(false)
    }
}

#[interface(name = "org.bluez.Agent1")]
impl Agent {
    async fn release(&self) {}

    async fn request_pin_code(
        &self,
        _device: ObjectPath<'_>,
    ) -> Result<String, AgentError> {
        Err(AgentError::Rejected("no PIN".into()))
    }

    async fn display_pin_code(
        &self,
        _device: ObjectPath<'_>,
        _pincode: String,
    ) {
    }

    async fn request_passkey(
        &self,
        _device: ObjectPath<'_>,
    ) -> Result<u32, AgentError> {
        Err(AgentError::Rejected("no passkey".into()))
    }

    async fn display_passkey(
        &self,
        _device: ObjectPath<'_>,
        _passkey: u32,
        _entered: u16,
    ) {
    }

    async fn request_confirmation(
        &self,
        _device: ObjectPath<'_>,
        _passkey: u32,
    ) -> Result<(), AgentError> {
        if allow_pairing(self.gate.is_open()) {
            Ok(())
        } else {
            Err(AgentError::Rejected("the pairing window is closed".into()))
        }
    }

    async fn request_authorization(
        &self,
        _device: ObjectPath<'_>,
    ) -> Result<(), AgentError> {
        if allow_pairing(self.gate.is_open()) {
            Ok(())
        } else {
            Err(AgentError::Rejected("the pairing window is closed".into()))
        }
    }

    async fn authorize_service(
        &self,
        device: ObjectPath<'_>,
        uuid: String,
    ) -> Result<(), AgentError> {
        let open = self.gate.is_open();
        let paired = if open {
            false
        } else {
            self.device_is_paired(&device).await
        };
        if allow_service(open, paired, &uuid) {
            Ok(())
        } else {
            Err(AgentError::Rejected(
                "not an audio service of a paired device".into(),
            ))
        }
    }

    async fn cancel(&self) {}
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum EndpointError {
    #[zbus(error)]
    ZBus(zbus::Error),
    InvalidArguments(String),
}

/// The A2DP sink endpoint. In this release it lets a source configure a
/// stream and goes no further: the transport is never acquired.
struct Endpoint {
    events: broadcast::Sender<Event>,
}

#[interface(name = "org.bluez.MediaEndpoint1")]
impl Endpoint {
    async fn select_configuration(
        &self,
        capabilities: Vec<u8>,
    ) -> Result<Vec<u8>, EndpointError> {
        select_sbc_configuration(&capabilities)
            .map(|c| c.to_vec())
            .ok_or_else(|| {
                EndpointError::InvalidArguments(
                    "no common SBC configuration".into(),
                )
            })
    }

    async fn set_configuration(
        &self,
        transport: ObjectPath<'_>,
        _properties: HashMap<String, OwnedValue>,
    ) {
        tracing::debug!(transport = %transport, "sink configured by a source; stream left unacquired");
        let _ = self.events.send(Event::Changed);
    }

    async fn clear_configuration(&self, _transport: ObjectPath<'_>) {
        let _ = self.events.send(Event::Changed);
    }

    async fn release(&self) {}
}

// ----- the stack -----

/// Connects to the stack over the system bus.
pub struct SystemConnector;

#[async_trait]
impl Connector for SystemConnector {
    async fn connect(&self) -> Result<Arc<dyn Bluez>, BtError> {
        Ok(Arc::new(SystemBluez::connect().await?))
    }
}

/// The stack, over one bus connection.
pub struct SystemBluez {
    conn: Connection,
    tx: broadcast::Sender<Event>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl SystemBluez {
    /// Connect, and start listening for changes. Fails as unavailable when
    /// there is no bus or the stack does not answer.
    pub async fn connect() -> Result<Self, BtError> {
        let conn = Connection::system()
            .await
            .map_err(|e| BtError::Unavailable(e.to_string()))?;
        let this = Self {
            conn,
            tx: broadcast::channel(64).0,
            tasks: Mutex::new(Vec::new()),
        };
        // The stack must answer (this also starts it where it is activated by
        // the bus).
        this.managed().await.map_err(|e| match e {
            BtError::Refused(t) => BtError::Unavailable(t),
            other => other,
        })?;
        let task = this.spawn_watcher().await?;
        this.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(task);
        Ok(this)
    }

    async fn managed(&self) -> Result<Managed, BtError> {
        self.conn
            .call_method(
                Some(BLUEZ),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .await
            .map_err(err)?
            .body()
            .deserialize::<Managed>()
            .map_err(|e| BtError::Refused(e.to_string()))
    }

    async fn adapter_path(&self) -> Result<String, BtError> {
        let managed = self.managed().await?;
        let mut paths: Vec<&OwnedObjectPath> = managed
            .iter()
            .filter(|(_, ifaces)| ifaces.contains_key(ADAPTER_IFACE))
            .map(|(p, _)| p)
            .collect();
        paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        paths
            .first()
            .map(|p| p.as_str().to_string())
            .ok_or(BtError::NoAdapter)
    }

    async fn set_prop(
        &self,
        path: &str,
        iface: &str,
        name: &str,
        value: Value<'_>,
    ) -> Result<(), BtError> {
        // The stack answers "busy" while the radio is changing state: ask again.
        let mut last = BtError::Refused("busy".into());
        for attempt in 0..4 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            match self
                .conn
                .call_method(
                    Some(BLUEZ),
                    path,
                    Some(PROPS_IFACE),
                    "Set",
                    &(iface, name, &value),
                )
                .await
            {
                Ok(_) => return Ok(()),
                Err(e) => {
                    let mapped = err(e);
                    if matches!(&mapped, BtError::Refused(t) if t.to_ascii_lowercase().contains("busy"))
                    {
                        last = mapped;
                        continue;
                    }
                    return Err(mapped);
                }
            }
        }
        Err(last)
    }

    async fn spawn_watcher(&self) -> Result<JoinHandle<()>, BtError> {
        let conn = self.conn.clone();
        let tx = self.tx.clone();
        let rule = |iface: &'static str,
                    member: &'static str,
                    sender: &'static str| {
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(sender)
                .and_then(|b| b.interface(iface))
                .and_then(|b| b.member(member))
                .map(|b| b.build())
                .map_err(|e| BtError::Unavailable(e.to_string()))
        };
        let mut props = MessageStream::for_match_rule(
            rule(
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                BLUEZ,
            )?,
            &conn,
            Some(256),
        )
        .await
        .map_err(err)?;
        let mut added = MessageStream::for_match_rule(
            rule(
                "org.freedesktop.DBus.ObjectManager",
                "InterfacesAdded",
                BLUEZ,
            )?,
            &conn,
            Some(64),
        )
        .await
        .map_err(err)?;
        let mut removed = MessageStream::for_match_rule(
            rule(
                "org.freedesktop.DBus.ObjectManager",
                "InterfacesRemoved",
                BLUEZ,
            )?,
            &conn,
            Some(64),
        )
        .await
        .map_err(err)?;
        let mut owner = MessageStream::for_match_rule(
            rule(
                "org.freedesktop.DBus",
                "NameOwnerChanged",
                "org.freedesktop.DBus",
            )?,
            &conn,
            Some(64),
        )
        .await
        .map_err(err)?;
        Ok(tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(Ok(m)) = props.next() => {
                        let path = m.header().path().map(|p| p.to_string()).unwrap_or_default();
                        let Ok((iface, changed, _)) =
                            m.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                        else { continue };
                        if iface == TRANSPORT_IFACE {
                            if let Some(state) = string_prop(&changed, "State") {
                                let _ = tx.send(Event::Transport {
                                    path: path.clone(),
                                    state: TransportState::parse(&state),
                                });
                            }
                            if changed.contains_key("Volume") {
                                if let Some(a) = device_of_transport(&path) {
                                    let _ = tx.send(Event::Remote(a));
                                }
                            }
                            continue;
                        }
                        if iface == PLAYER_IFACE {
                            if let Some(a) = device_of_transport(&path) {
                                let _ = tx.send(Event::Remote(a));
                            }
                            continue;
                        }
                        if iface == DEVICE_IFACE && bool_prop(&changed, "Paired") == Some(true) {
                            if let Some(a) = address_of_path(&path) {
                                let _ = tx.send(Event::Paired(a));
                                continue;
                            }
                        }
                        if iface == DEVICE_IFACE || iface == ADAPTER_IFACE || iface.starts_with("org.bluez.Media") {
                            let _ = tx.send(Event::Changed);
                        }
                    }
                    Some(Ok(m)) = added.next() => {
                        // a transport appears already configured, possibly already pending
                        if let Ok((path, ifaces)) = m.body().deserialize::<(OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>)>() {
                            if let Some(t) = ifaces.get(TRANSPORT_IFACE) {
                                let state = string_prop(t, "State")
                                    .map(|w| TransportState::parse(&w))
                                    .unwrap_or(TransportState::Idle);
                                let _ = tx.send(Event::Transport { path: path.as_str().to_string(), state });
                                continue;
                            }
                            if ifaces.contains_key(PLAYER_IFACE) {
                                if let Some(a) = device_of_transport(path.as_str()) {
                                    let _ = tx.send(Event::Remote(a));
                                    continue;
                                }
                            }
                        }
                        let _ = tx.send(Event::Changed);
                    }
                    Some(Ok(m)) = removed.next() => {
                        if let Ok((path, ifaces)) = m.body().deserialize::<(OwnedObjectPath, Vec<String>)>() {
                            if ifaces.iter().any(|i| i == TRANSPORT_IFACE) {
                                let _ = tx.send(Event::Transport { path: path.as_str().to_string(), state: TransportState::Idle });
                                continue;
                            }
                            if ifaces.iter().any(|i| i == PLAYER_IFACE) {
                                if let Some(a) = device_of_transport(path.as_str()) {
                                    let _ = tx.send(Event::Remote(a));
                                    continue;
                                }
                            }
                        }
                        let _ = tx.send(Event::Changed);
                    }
                    Some(Ok(m)) = owner.next() => {
                        if let Ok((name, _old, new)) = m.body().deserialize::<(String, String, String)>() {
                            if name == BLUEZ {
                                let _ = tx.send(if new.is_empty() { Event::Gone } else { Event::Back });
                            }
                        }
                    }
                    else => { let _ = tx.send(Event::Gone); break; }
                }
            }
        }))
    }
}

impl Drop for SystemBluez {
    fn drop(&mut self) {
        for t in self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            t.abort();
        }
    }
}

#[async_trait]
impl Bluez for SystemBluez {
    async fn adapter(&self) -> Result<AdapterInfo, BtError> {
        let path = self.adapter_path().await?;
        let all: HashMap<String, OwnedValue> = self
            .conn
            .call_method(
                Some(BLUEZ),
                path.as_str(),
                Some(PROPS_IFACE),
                "GetAll",
                &(ADAPTER_IFACE,),
            )
            .await
            .map_err(err)?
            .body()
            .deserialize()
            .map_err(|e| BtError::Refused(e.to_string()))?;
        Ok(adapter_from(&all))
    }

    async fn set_powered(&self, on: bool) -> Result<(), BtError> {
        let path = self.adapter_path().await?;
        self.set_prop(&path, ADAPTER_IFACE, "Powered", Value::from(on))
            .await
    }

    async fn set_discoverable(&self, on: bool) -> Result<(), BtError> {
        let path = self.adapter_path().await?;
        self.set_prop(&path, ADAPTER_IFACE, "Discoverable", Value::from(on))
            .await
    }

    async fn set_pairable(&self, on: bool) -> Result<(), BtError> {
        let path = self.adapter_path().await?;
        self.set_prop(&path, ADAPTER_IFACE, "Pairable", Value::from(on))
            .await
    }

    async fn set_timeouts(
        &self,
        discoverable: u32,
        pairable: u32,
    ) -> Result<(), BtError> {
        let path = self.adapter_path().await?;
        self.set_prop(
            &path,
            ADAPTER_IFACE,
            "DiscoverableTimeout",
            Value::from(discoverable),
        )
        .await?;
        self.set_prop(
            &path,
            ADAPTER_IFACE,
            "PairableTimeout",
            Value::from(pairable),
        )
        .await
    }

    async fn register_endpoint(&self) -> Result<(), BtError> {
        let adapter = self.adapter_path().await?;
        let server = self.conn.object_server();
        // A previous registration of ours on this connection is replaced.
        let _ = server.remove::<Endpoint, _>(ENDPOINT_PATH).await;
        server
            .at(
                ENDPOINT_PATH,
                Endpoint {
                    events: self.tx.clone(),
                },
            )
            .await
            .map_err(err)?;
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("UUID", Value::from(SINK_UUID));
        props.insert("Codec", Value::from(0u8));
        props.insert("Capabilities", Value::from(SBC_CAPABILITIES.to_vec()));
        let endpoint = ObjectPath::try_from(ENDPOINT_PATH)
            .map_err(|e| BtError::Refused(e.to_string()))?;
        let result = self
            .conn
            .call_method(
                Some(BLUEZ),
                adapter.as_str(),
                Some("org.bluez.Media1"),
                "RegisterEndpoint",
                &(endpoint, props),
            )
            .await;
        match result {
            Ok(_) => Ok(()),
            Err(e) => {
                self.unregister_endpoint().await;
                Err(err(e))
            }
        }
    }

    async fn unregister_endpoint(&self) {
        if let Ok(adapter) = self.adapter_path().await {
            if let Ok(ep) = ObjectPath::try_from(ENDPOINT_PATH) {
                let _ = self
                    .conn
                    .call_method(
                        Some(BLUEZ),
                        adapter.as_str(),
                        Some("org.bluez.Media1"),
                        "UnregisterEndpoint",
                        &(ep,),
                    )
                    .await;
            }
        }
        let _ = self
            .conn
            .object_server()
            .remove::<Endpoint, _>(ENDPOINT_PATH)
            .await;
    }

    async fn register_agent(
        &self,
        gate: Arc<PairingGate>,
    ) -> Result<(), BtError> {
        let server = self.conn.object_server();
        // A window being restarted replaces the agent it had.
        self.unregister_agent().await;
        server
            .at(
                AGENT_PATH,
                Agent {
                    gate,
                    conn: self.conn.clone(),
                },
            )
            .await
            .map_err(err)?;
        let agent = ObjectPath::try_from(AGENT_PATH)
            .map_err(|e| BtError::Refused(e.to_string()))?;
        let result = async {
            self.conn
                .call_method(
                    Some(BLUEZ),
                    "/org/bluez",
                    Some("org.bluez.AgentManager1"),
                    "RegisterAgent",
                    &(&agent, "NoInputNoOutput"),
                )
                .await
                .map_err(err)?;
            self.conn
                .call_method(
                    Some(BLUEZ),
                    "/org/bluez",
                    Some("org.bluez.AgentManager1"),
                    "RequestDefaultAgent",
                    &(&agent,),
                )
                .await
                .map_err(err)?;
            Ok::<(), BtError>(())
        }
        .await;
        if result.is_err() {
            self.unregister_agent().await;
        }
        result
    }

    async fn unregister_agent(&self) {
        if let Ok(agent) = ObjectPath::try_from(AGENT_PATH) {
            let _ = self
                .conn
                .call_method(
                    Some(BLUEZ),
                    "/org/bluez",
                    Some("org.bluez.AgentManager1"),
                    "UnregisterAgent",
                    &(agent,),
                )
                .await;
        }
        let _ = self
            .conn
            .object_server()
            .remove::<Agent, _>(AGENT_PATH)
            .await;
    }

    async fn trust(&self, address: &str) -> Result<(), BtError> {
        let adapter = self.adapter_path().await?;
        let device = format!(
            "{adapter}/dev_{}",
            address.replace(':', "_").to_ascii_uppercase()
        );
        self.set_prop(&device, DEVICE_IFACE, "Trusted", Value::from(true))
            .await
    }

    async fn devices(&self) -> Result<Vec<DeviceInfo>, BtError> {
        let adapter = self.adapter_path().await?;
        let mut out: Vec<DeviceInfo> = self
            .managed()
            .await?
            .iter()
            .filter(|(p, _)| p.as_str().starts_with(&format!("{adapter}/dev_")))
            .filter_map(|(_, ifaces)| {
                ifaces.get(DEVICE_IFACE).and_then(device_from)
            })
            .collect();
        out.sort_by(|a, b| a.address.cmp(&b.address));
        Ok(out)
    }

    async fn remove_device(&self, address: &str) -> Result<(), BtError> {
        let adapter = self.adapter_path().await?;
        let device = format!(
            "{adapter}/dev_{}",
            address.replace(':', "_").to_ascii_uppercase()
        );
        let known = self
            .devices()
            .await?
            .iter()
            .any(|d| d.address.eq_ignore_ascii_case(address));
        if !known {
            return Err(BtError::NotFound);
        }
        let path = ObjectPath::try_from(device.as_str())
            .map_err(|e| BtError::Refused(e.to_string()))?;
        self.conn
            .call_method(
                Some(BLUEZ),
                adapter.as_str(),
                Some(ADAPTER_IFACE),
                "RemoveDevice",
                &(path,),
            )
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn open_transport(
        &self,
        path: &str,
    ) -> Result<Box<dyn Transport>, BtError> {
        let reply = self
            .conn
            .call_method(
                Some(BLUEZ),
                path,
                Some(TRANSPORT_IFACE),
                "Acquire",
                &(),
            )
            .await
            .map_err(err)?;
        let (fd, read_mtu, _write_mtu) = reply
            .body()
            .deserialize::<(zbus::zvariant::OwnedFd, u16, u16)>()
            .map_err(|e| BtError::Refused(e.to_string()))?;
        let link =
            LinkTransport::take(std::os::fd::OwnedFd::from(fd), read_mtu)
                .map_err(|e| BtError::Refused(e.to_string()))?;
        Ok(Box::new(link))
    }

    async fn release_transport(&self, path: &str) {
        let _ = self
            .conn
            .call_method(
                Some(BLUEZ),
                path,
                Some(TRANSPORT_IFACE),
                "Release",
                &(),
            )
            .await;
    }

    async fn remote(&self, address: &str) -> Result<RemoteInfo, BtError> {
        let adapter = self.adapter_path().await?;
        let dev = format!(
            "{adapter}/dev_{}",
            address.replace(':', "_").to_ascii_uppercase()
        );
        let managed = self.managed().await?;
        if !managed.keys().any(|p| p.as_str() == dev) {
            return Err(BtError::NotFound);
        }
        Ok(remote_from(&managed, &dev))
    }

    async fn control(
        &self,
        address: &str,
        command: PlayerCommand,
    ) -> Result<(), BtError> {
        let adapter = self.adapter_path().await?;
        let dev = format!(
            "{adapter}/dev_{}",
            address.replace(':', "_").to_ascii_uppercase()
        );
        let managed = self.managed().await?;
        let path = player_path(&managed, &dev).ok_or(BtError::NotFound)?;
        let method = match command {
            PlayerCommand::Play => "Play",
            PlayerCommand::Pause => "Pause",
            PlayerCommand::Stop => "Stop",
            PlayerCommand::Next => "Next",
            PlayerCommand::Previous => "Previous",
            PlayerCommand::FastForward => "FastForward",
            PlayerCommand::Rewind => "Rewind",
            PlayerCommand::Release => "Release",
        };
        self.conn
            .call_method(
                Some(BLUEZ),
                path.as_str(),
                Some(PLAYER_IFACE),
                method,
                &(),
            )
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn set_remote_volume(
        &self,
        address: &str,
        raw: u16,
    ) -> Result<(), BtError> {
        let adapter = self.adapter_path().await?;
        let dev = format!(
            "{adapter}/dev_{}",
            address.replace(':', "_").to_ascii_uppercase()
        );
        let managed = self.managed().await?;
        let path = volume_transport(&managed, &dev).ok_or(BtError::NotFound)?;
        self.set_prop(
            &path,
            TRANSPORT_IFACE,
            "Volume",
            Value::from(raw.min(VOLUME_MAX)),
        )
        .await
    }

    async fn list_items(&self, address: &str) -> Result<Listing, BtError> {
        let (managed, player) = self.browsable_player(address).await?;
        let mut filter: HashMap<&str, Value<'_>> = HashMap::new();
        filter.insert("Start", Value::from(0u32));
        filter.insert("End", Value::from((LIST_MAX - 1) as u32));
        let reply = self
            .conn
            .call_method(
                Some(BLUEZ),
                player.as_str(),
                Some(FOLDER_IFACE),
                "ListItems",
                &(filter,),
            )
            .await
            .map_err(err)?;
        let listed: Vec<(OwnedObjectPath, HashMap<String, OwnedValue>)> = reply
            .body()
            .deserialize()
            .map_err(|e| BtError::Refused(e.to_string()))?;
        let folder = managed
            .get(
                &OwnedObjectPath::try_from(player.clone())
                    .map_err(|e| BtError::Refused(e.to_string()))?,
            )
            .and_then(|i| i.get(FOLDER_IFACE))
            .and_then(|f| string_prop(f, "Name"))
            .and_then(|n| clean_name(&n));
        Ok(Listing {
            folder,
            items: listed
                .iter()
                .filter_map(|(p, m)| item_from(p.as_str(), m))
                .take(LIST_MAX)
                .collect(),
        })
    }

    async fn open_folder(
        &self,
        address: &str,
        path: &str,
    ) -> Result<(), BtError> {
        let (_, player) = self.browsable_player(address).await?;
        let item = item_path_under(&player, path)?;
        self.conn
            .call_method(
                Some(BLUEZ),
                player.as_str(),
                Some(FOLDER_IFACE),
                "ChangeFolder",
                &(item,),
            )
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn play_item(
        &self,
        address: &str,
        path: &str,
    ) -> Result<(), BtError> {
        let (_, player) = self.browsable_player(address).await?;
        let item = item_path_under(&player, path)?;
        self.conn
            .call_method(
                Some(BLUEZ),
                item.as_str(),
                Some(ITEM_IFACE),
                "Play",
                &(),
            )
            .await
            .map_err(err)?;
        Ok(())
    }

    fn events(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}

impl SystemBluez {
    /// The stack's objects and the path of a device's player, when it has
    /// one the phone lets be browsed.
    async fn browsable_player(
        &self,
        address: &str,
    ) -> Result<(Managed, String), BtError> {
        let adapter = self.adapter_path().await?;
        let dev = format!(
            "{adapter}/dev_{}",
            address.replace(':', "_").to_ascii_uppercase()
        );
        let managed = self.managed().await?;
        let player = player_path(&managed, &dev).ok_or(BtError::NotFound)?;
        let browsable = managed
            .iter()
            .find(|(p, _)| p.as_str() == player)
            .and_then(|(_, i)| i.get(PLAYER_IFACE))
            .and_then(|m| bool_prop(m, "Browsable"))
            .unwrap_or(false);
        if !browsable {
            return Err(BtError::NotFound);
        }
        Ok((managed, player))
    }
}

/// `path` as an object path, only if it lies under `player`: the sink calls
/// nothing on the bus that the player's own library did not give.
pub(crate) fn item_path_under(
    player: &str,
    path: &str,
) -> Result<OwnedObjectPath, BtError> {
    let under = path
        .strip_prefix(player)
        .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1);
    if !under {
        return Err(BtError::Refused(
            "that is not an entry of the phone's library".into(),
        ));
    }
    OwnedObjectPath::try_from(path.to_string())
        .map_err(|_| BtError::Refused("that is not an object path".into()))
}

/// A stream taken from the stack: a non-blocking socket of packets.
///
/// The descriptor is wrapped as a tokio `UnixStream`, which is only a way to
/// have the reactor watch a socket and read it: the calls made on it are
/// `read` and readiness polling, so it serves the stack's packet socket as it
/// served the plain file before. Wrapping an owned descriptor is safe code;
/// the constructor that took a raw one is `unsafe` and the workspace forbids
/// unsafe code.
struct LinkTransport {
    io: tokio::net::UnixStream,
    buf: Vec<u8>,
}

impl LinkTransport {
    /// Take the descriptor the stack handed over. Must run inside the
    /// runtime, as the reactor registration needs it.
    fn take(fd: std::os::fd::OwnedFd, read_mtu: u16) -> std::io::Result<Self> {
        let stream = std::os::unix::net::UnixStream::from(fd);
        // The stack hands the stream over non-blocking; make sure, as
        // `from_std` requires it.
        stream.set_nonblocking(true)?;
        Ok(Self {
            io: tokio::net::UnixStream::from_std(stream)?,
            buf: vec![0u8; usize::from(read_mtu).clamp(64, 65_535)],
        })
    }
}

#[async_trait]
impl Transport for LinkTransport {
    async fn recv(&mut self) -> Result<Option<Vec<u8>>, BtError> {
        loop {
            // Reads wait on the reactor, never on a thread.
            self.io
                .readable()
                .await
                .map_err(|e| BtError::Unavailable(e.to_string()))?;
            match self.io.try_read(&mut self.buf) {
                Ok(0) => return Ok(None),
                Ok(n) => return Ok(Some(self.buf[..n].to_vec())),
                Err(e) => {
                    use std::io::ErrorKind::*;
                    match e.kind() {
                        WouldBlock | Interrupted => continue,
                        // the link went: that is the end of the stream, not a fault
                        ConnectionReset | ConnectionAborted | BrokenPipe
                        | NotConnected | UnexpectedEof => return Ok(None),
                        _ => return Err(BtError::Unavailable(e.to_string())),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The descriptor the stack hands over, as a packet socket: a datagram
    /// pair keeps packet boundaries the way the stack's socket does.
    fn packet_pair() -> (std::os::unix::net::UnixDatagram, LinkTransport) {
        let (ours, theirs) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let link = LinkTransport::take(std::os::fd::OwnedFd::from(theirs), 672)
            .unwrap();
        (ours, link)
    }

    #[tokio::test]
    async fn each_packet_comes_whole_and_in_order() {
        let (peer, mut link) = packet_pair();
        let sent: Vec<Vec<u8>> =
            vec![vec![1; 5], vec![2], vec![3; 200], vec![4; 672]];
        for p in &sent {
            peer.send(p).unwrap();
        }
        for want in &sent {
            let got = link.recv().await.unwrap().expect("a packet");
            assert_eq!(&got, want, "a packet must keep its boundary");
        }
    }

    #[tokio::test]
    async fn recv_waits_for_the_reactor_and_wakes_on_a_packet() {
        let (peer, mut link) = packet_pair();
        let sender = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            peer.send(&[9, 8, 7]).unwrap();
            peer
        });
        let started = std::time::Instant::now();
        let got = link.recv().await.unwrap().expect("a packet");
        assert_eq!(got, vec![9, 8, 7]);
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(100),
            "recv returned before anything was sent"
        );
        drop(sender.await.unwrap());
    }

    #[tokio::test]
    async fn the_link_closing_ends_the_stream_cleanly() {
        use std::io::Write;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut link =
            LinkTransport::take(std::os::fd::OwnedFd::from(theirs), 672)
                .unwrap();
        (&ours).write_all(&[5, 5, 5]).unwrap();
        drop(ours);
        assert_eq!(link.recv().await.unwrap(), Some(vec![5, 5, 5]));
        assert_eq!(link.recv().await.unwrap(), None, "the end is not a fault");
    }

    #[tokio::test]
    async fn a_link_the_peer_shut_down_is_the_end_of_the_stream() {
        // the peer shutting the socket down reads as end of stream
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut link =
            LinkTransport::take(std::os::fd::OwnedFd::from(theirs), 64)
                .unwrap();
        ours.shutdown(std::net::Shutdown::Both).unwrap();
        assert_eq!(link.recv().await.unwrap(), None);
    }

    #[test]
    fn a_device_path_gives_its_address() {
        assert_eq!(
            address_of_path("/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72").as_deref(),
            Some("E0:8F:4C:9E:A7:72")
        );
        for not in [
            "/org/bluez/hci0",
            "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd0",
            "/org/bluez/hci0/dev_E0_8F",
            "/org/bluez/hci0/dev_ZZ_8F_4C_9E_A7_72",
            "",
        ] {
            assert_eq!(address_of_path(not), None, "{not:?}");
        }
    }

    #[test]
    fn the_stacks_errors_become_ours() {
        assert_eq!(
            classify("org.bluez.Error.Failed: Blocked through rfkill"),
            BtError::Blocked
        );
        assert!(matches!(
            classify("org.freedesktop.DBus.Error.ServiceUnknown: The name org.bluez was not provided by any .service files"),
            BtError::Unavailable(_)
        ));
        assert!(matches!(
            classify(
                "org.freedesktop.DBus.Error.NoReply: did not receive a reply"
            ),
            BtError::Unavailable(_)
        ));
        assert_eq!(
            classify("org.bluez.Error.DoesNotExist: No such adapter"),
            BtError::NoAdapter
        );
        assert!(matches!(
            classify("org.bluez.Error.NotPermitted"),
            BtError::Refused(_)
        ));
    }

    #[test]
    fn the_configuration_chosen_is_in_what_both_sides_support() {
        // everything on offer: 44.1 kHz, joint stereo, 16 blocks, 8 subbands,
        // loudness allocation, bitpool 53
        assert_eq!(
            select_sbc_configuration(&[0xff, 0xff, 2, 250]),
            Some([0x21, 0x15, 53, 53])
        );
        // a source offering only 48 kHz stereo, 8 blocks, 4 subbands, SNR, bitpool 10..30
        assert_eq!(
            select_sbc_configuration(&[
                0x10 | 0x02,
                0x40 | 0x08 | 0x02,
                10,
                30
            ]),
            Some([0x12, 0x4A, 30, 30])
        );
        // nothing in common: a mode we do not offer cannot be asked for
        assert_eq!(select_sbc_configuration(&[0x20, 0x00, 2, 53]), None);
        // a bitpool range that does not meet ours
        assert_eq!(select_sbc_configuration(&[0xff, 0xff, 60, 100]), None);
        // not SBC at all
        assert_eq!(select_sbc_configuration(&[1, 2, 3]), None);
        assert_eq!(select_sbc_configuration(&[]), None);
    }

    #[test]
    fn what_we_offer_is_what_the_decoder_reads() {
        // both sampling rates, all four modes, every block count, both
        // subband counts, both allocation methods, bitpool 2 to 53
        let [b0, b1, lo, hi] = SBC_CAPABILITIES;
        assert_eq!(b0 & 0xf0, 0x30, "44.1 and 48 kHz");
        assert_eq!(b0 & 0x0f, 0x0f, "mono, dual, stereo, joint");
        assert_eq!(b1 & 0xf0, 0xf0, "4, 8, 12, 16 blocks");
        assert_eq!(b1 & 0x0c, 0x0c, "4 and 8 subbands");
        assert_eq!(b1 & 0x03, 0x03, "loudness and SNR");
        assert_eq!((lo, hi), (2, 53));
    }

    // ----- what a phone's player looks like to the stack -----

    fn ov(v: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(v.into()).unwrap()
    }

    fn track_dict(pairs: Vec<(&str, Value<'static>)>) -> OwnedValue {
        let m: HashMap<String, Value<'static>> =
            pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        OwnedValue::try_from(Value::from(zbus::zvariant::Dict::from(m)))
            .unwrap()
    }

    fn player_props(
        status: &str,
        track: OwnedValue,
        position: Option<u32>,
    ) -> HashMap<String, OwnedValue> {
        let mut m = HashMap::new();
        m.insert("Status".to_string(), ov(status.to_string()));
        m.insert("Track".to_string(), track);
        if let Some(p) = position {
            m.insert("Position".to_string(), ov(p));
        }
        m
    }

    #[test]
    fn a_players_track_is_read_as_the_phone_gave_it() {
        let t = track_dict(vec![
            ("Title", Value::from("Weathervane".to_string())),
            ("Artist", Value::from("Hunter Metts".to_string())),
            ("Album", Value::from("Weathervane".to_string())),
            ("Duration", Value::from(224_173u32)),
            ("TrackNumber", Value::from(3u32)),
            ("NumberOfTracks", Value::from(12u32)),
        ]);
        let p = player_from(&player_props("playing", t, Some(1500)))
            .expect("a player");
        assert_eq!(p.status, PlayStatus::Playing);
        assert_eq!(p.position_ms, Some(1500));
        assert_eq!(p.track.title.as_deref(), Some("Weathervane"));
        assert_eq!(p.track.artist.as_deref(), Some("Hunter Metts"));
        assert_eq!(p.track.album.as_deref(), Some("Weathervane"));
        assert_eq!(p.track.duration_ms, Some(224_173));
        assert_eq!(p.track.track_number, Some(3));
        assert_eq!(p.track.track_count, Some(12));
    }

    #[test]
    fn a_track_the_phone_left_out_or_left_blank_is_absent() {
        let t = track_dict(vec![
            ("Title", Value::from("  ".to_string())),
            ("Artist", Value::from("Someone".to_string())),
        ]);
        let p = player_from(&player_props("paused", t, None)).unwrap();
        assert_eq!(p.status, PlayStatus::Paused);
        assert_eq!(p.track.title, None);
        assert_eq!(p.track.artist.as_deref(), Some("Someone"));
        assert_eq!(p.track.duration_ms, None);
        assert_eq!(p.position_ms, None);
        let mut no_track = HashMap::new();
        no_track.insert("Status".to_string(), ov("stopped".to_string()));
        let p = player_from(&no_track).unwrap();
        assert!(p.track.is_empty());
    }

    #[test]
    fn a_player_with_no_status_the_sink_knows_is_not_described() {
        let t = track_dict(vec![]);
        assert!(player_from(&player_props("warp-speed", t, None)).is_none());
        assert!(player_from(&HashMap::new()).is_none());
    }

    type Props = HashMap<String, OwnedValue>;

    fn managed_with(objects: Vec<(&str, Vec<(&str, Props)>)>) -> Managed {
        objects
            .into_iter()
            .map(|(p, ifaces)| {
                (
                    OwnedObjectPath::try_from(p.to_string()).unwrap(),
                    ifaces
                        .into_iter()
                        .map(|(i, m)| (i.to_string(), m))
                        .collect(),
                )
            })
            .collect()
    }

    fn transport_props(
        state: &str,
        volume: u16,
    ) -> HashMap<String, OwnedValue> {
        let mut m = HashMap::new();
        m.insert("State".to_string(), ov(state.to_string()));
        m.insert("Volume".to_string(), ov(volume));
        m
    }

    #[test]
    fn a_devices_remote_is_its_playing_player_and_its_active_transports_volume()
    {
        const DEV: &str = "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72";
        const OTHER: &str = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF";
        let idle = player_props("paused", track_dict(vec![]), None);
        let live = player_props(
            "playing",
            track_dict(vec![("Title", Value::from("Live".to_string()))]),
            None,
        );
        let m = managed_with(vec![
            (DEV, vec![]),
            (
                "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/player0",
                vec![(PLAYER_IFACE, idle.clone())],
            ),
            (
                "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/player1",
                vec![(PLAYER_IFACE, live)],
            ),
            (
                "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd0",
                vec![(TRANSPORT_IFACE, transport_props("idle", 10))],
            ),
            (
                "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd1",
                vec![(TRANSPORT_IFACE, transport_props("active", 99))],
            ),
            // another device's player and volume are not this one's
            (
                "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/player0",
                vec![(PLAYER_IFACE, idle)],
            ),
            (
                "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/fd0",
                vec![(TRANSPORT_IFACE, transport_props("active", 7))],
            ),
            (OTHER, vec![]),
        ]);
        let r = remote_from(&m, DEV);
        assert_eq!(r.volume, Some(99));
        let p = r.player.expect("a player");
        assert_eq!(p.status, PlayStatus::Playing);
        assert_eq!(p.track.title.as_deref(), Some("Live"));
        assert_eq!(
            player_path(&m, DEV).as_deref(),
            Some("/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/player1"),
            "the player that is playing is the one commands go to"
        );
        let none = remote_from(&m, "/org/bluez/hci0/dev_11_22_33_44_55_66");
        assert_eq!(none, RemoteInfo::default());
        assert_eq!(
            player_path(&m, "/org/bluez/hci0/dev_11_22_33_44_55_66"),
            None
        );
    }

    #[test]
    fn a_volume_past_the_stacks_scale_is_the_top_of_it() {
        const DEV: &str = "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72";
        let m = managed_with(vec![(
            "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd0",
            vec![(TRANSPORT_IFACE, transport_props("active", 4000))],
        )]);
        assert_eq!(remote_from(&m, DEV).volume, Some(VOLUME_MAX));
    }

    // ----- browsing, and setting a volume -----

    #[test]
    fn a_player_says_whether_it_can_be_browsed() {
        let mut m = player_props("playing", track_dict(vec![]), None);
        assert!(!player_from(&m).unwrap().browsable, "unsaid is no");
        m.insert("Browsable".to_string(), ov(true));
        assert!(player_from(&m).unwrap().browsable);
        m.insert("Browsable".to_string(), ov(false));
        assert!(!player_from(&m).unwrap().browsable);
    }

    fn item_props(name: &str, ty: &str, playable: Option<bool>) -> Props {
        let mut m = HashMap::new();
        m.insert("Name".to_string(), ov(name.to_string()));
        m.insert("Type".to_string(), ov(ty.to_string()));
        if let Some(p) = playable {
            m.insert("Playable".to_string(), ov(p));
        }
        m
    }

    #[test]
    fn a_library_entry_is_read_as_the_phone_named_it() {
        let a = item_from(
            "/p/Filesystem/i1",
            &item_props("Song", "audio", Some(true)),
        )
        .unwrap();
        assert_eq!(
            (a.name.as_str(), a.kind, a.playable),
            ("Song", ItemKind::Audio, true)
        );
        let f = item_from(
            "/p/Filesystem",
            &item_props("Files", "folder", Some(false)),
        )
        .unwrap();
        assert_eq!((f.kind, f.playable), (ItemKind::Folder, false));
        // unsaid playable: audio plays, a folder does not
        assert!(
            item_from("/p/x", &item_props("S", "audio", None))
                .unwrap()
                .playable
        );
        assert!(
            !item_from("/p/x", &item_props("S", "folder", None))
                .unwrap()
                .playable
        );
        // a type the sink does not show is left out
        assert!(item_from("/p/x", &item_props("S", "hologram", None)).is_none());
        assert!(item_from("/p/x", &HashMap::new()).is_none());
    }

    #[test]
    fn a_name_is_shown_clean_and_a_blank_one_is_not_blank() {
        assert_eq!(clean_name("  A\u{7}B \n").as_deref(), Some("AB"));
        assert_eq!(clean_name("\u{7} "), None);
        assert_eq!(clean_name(&"x".repeat(1000)).unwrap().chars().count(), 256);
        let nameless =
            item_from("/p/x", &item_props("\u{7}", "audio", Some(true)))
                .unwrap();
        assert_eq!(nameless.name, "(no name)");
    }

    #[test]
    fn only_an_entry_under_the_players_own_path_is_called() {
        const P: &str = "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/player0";
        assert!(item_path_under(P, &format!("{P}/Filesystem/i1")).is_ok());
        assert!(item_path_under(P, &format!("{P}/Filesystem")).is_ok());
        for bad in [
            P.to_string(),
            format!("{P}/"),
            format!("{P}x/Filesystem"),
            "/org/bluez/hci0".to_string(),
            "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72".to_string(),
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/player0/Filesystem"
                .to_string(),
            format!("{P}/../../../hci0"),
            "not a path".to_string(),
            String::new(),
        ] {
            assert!(item_path_under(P, &bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_volume_is_set_on_the_transport_that_carries_one_an_active_one_first()
    {
        const DEV: &str = "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72";
        let m = managed_with(vec![
            (
                "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd0",
                vec![(TRANSPORT_IFACE, transport_props("idle", 10))],
            ),
            (
                "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd1",
                vec![(TRANSPORT_IFACE, transport_props("active", 99))],
            ),
            (
                "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/fd0",
                vec![(TRANSPORT_IFACE, transport_props("active", 7))],
            ),
        ]);
        assert_eq!(
            volume_transport(&m, DEV).as_deref(),
            Some("/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd1")
        );
        assert_eq!(
            volume_transport(&m, "/org/bluez/hci0/dev_11_22_33_44_55_66"),
            None
        );
        let none = managed_with(vec![(
            "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd0",
            vec![(TRANSPORT_IFACE, HashMap::new())],
        )]);
        assert_eq!(volume_transport(&none, DEV), None);
    }
}
