// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The platform's Bluetooth stack, as the plugin needs it.
//!
//! [`Bluez`] is the whole of what the receiver asks of the host stack: read
//! and set the adapter's flags, register the sink endpoint and the pairing
//! agent, list and remove devices, and be told when something changes. The
//! real implementation talks to the stack over the system message bus (see
//! [`crate::dbus`]); the tests use an in-memory fake of it.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::policy::PairingGate;

/// The A2DP sink profile.
pub const SINK_UUID: &str = "0000110b-0000-1000-8000-00805f9b34fb";

/// What the sink endpoint offers a source, as the four SBC capability bytes:
/// 44.1 and 48 kHz; mono, dual channel, stereo and joint stereo; 4, 8, 12 and
/// 16 blocks; 4 and 8 subbands; loudness and SNR allocation; bitpool 2 to 53.
pub const SBC_CAPABILITIES: [u8; 4] = [0x3f, 0xff, 2, 53];

/// The adapter as the stack reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    /// The adapter's address.
    pub address: String,
    /// The name a phone shows.
    pub alias: String,
    /// Whether the radio is on.
    pub powered: bool,
    /// Whether the adapter answers inquiries.
    pub discoverable: bool,
    /// Whether the adapter accepts pairing.
    pub pairable: bool,
    /// Seconds the stack leaves the adapter discoverable (0 = no limit).
    pub discoverable_timeout: u32,
    /// Seconds the stack leaves the adapter pairable (0 = no limit).
    pub pairable_timeout: u32,
}

/// A device the stack knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceInfo {
    /// The device's address.
    pub address: String,
    /// The name it gave.
    pub name: String,
    /// Whether it is paired with this adapter.
    pub paired: bool,
    /// Whether it is connected now.
    pub connected: bool,
}

/// Why a call to the stack failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BtError {
    /// The stack answers but there is no adapter.
    #[error("no Bluetooth adapter")]
    NoAdapter,
    /// The stack is not running or cannot be reached.
    #[error("the Bluetooth stack is unavailable: {0}")]
    Unavailable(String),
    /// The radio is blocked (rfkill) and the stack will not power it.
    #[error("the Bluetooth adapter is blocked")]
    Blocked,
    /// The stack refused a request.
    #[error("the Bluetooth stack refused: {0}")]
    Refused(String),
    /// A device it was asked about is not known.
    #[error("no such device")]
    NotFound,
}

/// Where a media transport is in its life: the stack's own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportState {
    /// Configured, not streaming.
    Idle,
    /// The source has started and is waiting for the sink to take the stream.
    Pending,
    /// The stream is being taken.
    Active,
}

impl TransportState {
    /// The stack's word for a state; anything unknown is idle.
    pub fn parse(word: &str) -> Self {
        match word {
            "pending" => TransportState::Pending,
            "active" => TransportState::Active,
            _ => TransportState::Idle,
        }
    }
}

/// The address of the device a media transport path belongs to
/// (`/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/fd3`).
pub fn device_of_transport(path: &str) -> Option<String> {
    let hex = path.split('/').find_map(|seg| seg.strip_prefix("dev_"))?;
    let addr = hex.replace('_', ":");
    crate::policy::is_address(&addr).then_some(addr)
}

/// A taken stream: packets off the link.
#[async_trait]
pub trait Transport: Send {
    /// The next packet. `None` when the link ended.
    async fn recv(&mut self) -> Result<Option<Vec<u8>>, BtError>;
}

/// Something changed that the plugin should look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A media transport changed state, appeared (with its state) or went
    /// (as idle).
    Transport {
        /// The transport's object path.
        path: String,
        /// Its state.
        state: TransportState,
    },
    /// A device or the adapter changed: read them again.
    Changed,
    /// A device finished pairing (address).
    Paired(String),
    /// The stack went away.
    Gone,
    /// The stack came back.
    Back,
}

/// The host Bluetooth stack.
#[async_trait]
pub trait Bluez: Send + Sync {
    /// The adapter now.
    async fn adapter(&self) -> Result<AdapterInfo, BtError>;
    /// Switch the radio.
    async fn set_powered(&self, on: bool) -> Result<(), BtError>;
    /// Allow or forbid inquiries.
    async fn set_discoverable(&self, on: bool) -> Result<(), BtError>;
    /// Allow or forbid pairing.
    async fn set_pairable(&self, on: bool) -> Result<(), BtError>;
    /// Set how long the stack keeps the adapter discoverable and pairable.
    async fn set_timeouts(
        &self,
        discoverable: u32,
        pairable: u32,
    ) -> Result<(), BtError>;
    /// Register the A2DP sink endpoint. It stays registered while the
    /// receiver is enabled; it lets a source configure a stream and makes
    /// nothing visible.
    async fn register_endpoint(&self) -> Result<(), BtError>;
    /// Take the endpoint back. Safe to call when none is held.
    async fn unregister_endpoint(&self);
    /// Register the pairing agent as the default agent, for `gate` to
    /// consult. **The host stack makes the adapter pairable whenever a
    /// default agent is registered**, so the agent exists only while the
    /// pairing window is open and at no other time.
    async fn register_agent(
        &self,
        gate: Arc<PairingGate>,
    ) -> Result<(), BtError>;
    /// Take the agent back; the stack makes the adapter unpairable again.
    /// Safe to call when none is held.
    async fn unregister_agent(&self);
    /// Mark a paired device trusted, so the stack authorises its audio
    /// profiles later without asking an agent (there is none outside the
    /// window).
    async fn trust(&self, address: &str) -> Result<(), BtError>;
    /// Every device the stack knows.
    async fn devices(&self) -> Result<Vec<DeviceInfo>, BtError>;
    /// Forget a device: disconnect it and drop its pairing.
    async fn remove_device(&self, address: &str) -> Result<(), BtError>;
    /// Take the stream of a media transport: until this is called a source
    /// that has started streaming is waiting.
    async fn open_transport(
        &self,
        path: &str,
    ) -> Result<Box<dyn Transport>, BtError>;
    /// Give the transport back. Best effort; safe to call when none is held.
    async fn release_transport(&self, path: &str);
    /// Be told of changes.
    fn events(&self) -> broadcast::Receiver<Event>;
}

/// Reaches the stack. Called at every start, so a stack that is not up yet is
/// found when it is.
#[async_trait]
pub trait Connector: Send + Sync {
    /// Connect to the stack.
    async fn connect(&self) -> Result<Arc<dyn Bluez>, BtError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stacks_words_for_a_transport_state() {
        assert_eq!(TransportState::parse("idle"), TransportState::Idle);
        assert_eq!(TransportState::parse("pending"), TransportState::Pending);
        assert_eq!(TransportState::parse("active"), TransportState::Active);
        assert_eq!(
            TransportState::parse("something new"),
            TransportState::Idle
        );
    }

    #[test]
    fn a_transport_path_names_its_device() {
        assert_eq!(
            device_of_transport("/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd3")
                .as_deref(),
            Some("E0:8F:4C:9E:A7:72")
        );
        for bad in [
            "",
            "/org/bluez/hci0",
            "/org/bluez/hci0/dev_E0_8F/fd0",
            "/x/dev_ZZ_8F_4C_9E_A7_72/fd0",
        ] {
            assert_eq!(device_of_transport(bad), None, "{bad:?}");
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A stack in memory, and the rules of the real one that matter here.

    use super::*;
    use std::sync::Mutex;

    pub(crate) struct FakeState {
        pub(crate) adapter: Option<AdapterInfo>,
        pub(crate) devices: Vec<DeviceInfo>,
        /// The sink endpoint is registered.
        pub(crate) endpoint: bool,
        /// A default agent is registered, with the gate it consults.
        pub(crate) gate: Option<Arc<PairingGate>>,
        /// Addresses marked trusted.
        pub(crate) trusted: Vec<String>,
        /// Powering the radio fails as blocked.
        pub(crate) blocked: bool,
        /// Registering the endpoint fails as refused.
        pub(crate) refuse_register: bool,
        /// Registering the agent fails as refused.
        pub(crate) refuse_agent: bool,
        /// Making the adapter discoverable fails (after the agent is in).
        pub(crate) refuse_discoverable: bool,
        /// Every state-changing call, in order.
        pub(crate) calls: Vec<String>,
        /// Every address `remove_device` was asked about, known or not.
        pub(crate) remove_asked: Vec<String>,
        /// Acquiring a transport fails as refused.
        pub(crate) refuse_acquire: bool,
        /// Transports taken and given back, in order.
        pub(crate) acquired: Vec<String>,
        pub(crate) released: Vec<String>,
        /// The packet queue of each transport a test has set up.
        pub(crate) links: std::collections::HashMap<
            String,
            tokio::sync::mpsc::UnboundedReceiver<Option<Vec<u8>>>,
        >,
    }

    /// What a test uses to play a source: packets in, or a hang-up.
    pub(crate) struct Link(tokio::sync::mpsc::UnboundedSender<Option<Vec<u8>>>);

    impl Link {
        pub(crate) fn send(&self, packet: Vec<u8>) {
            let _ = self.0.send(Some(packet));
        }
        pub(crate) fn hang_up(&self) {
            let _ = self.0.send(None);
        }
        /// The link fails with an error (an empty packet stands for it).
        pub(crate) fn fail(&self) {
            let _ = self.0.send(Some(Vec::new()));
        }
    }

    pub(crate) struct FakeTransport(
        tokio::sync::mpsc::UnboundedReceiver<Option<Vec<u8>>>,
    );

    #[async_trait]
    impl Transport for FakeTransport {
        async fn recv(&mut self) -> Result<Option<Vec<u8>>, BtError> {
            match self.0.recv().await.flatten() {
                Some(p) if p.is_empty() => {
                    Err(BtError::Unavailable("the link failed".into()))
                }
                other => Ok(other),
            }
        }
    }

    pub(crate) struct FakeBluez {
        pub(crate) st: Mutex<FakeState>,
        tx: broadcast::Sender<Event>,
    }

    pub(crate) fn adapter(powered: bool) -> AdapterInfo {
        AdapterInfo {
            address: "D8:3A:DD:B8:D6:75".into(),
            alias: "testspeaker".into(),
            powered,
            discoverable: false,
            pairable: false,
            discoverable_timeout: 180,
            pairable_timeout: 0,
        }
    }

    impl FakeBluez {
        pub(crate) fn new(adapter: Option<AdapterInfo>) -> Arc<Self> {
            let (tx, _) = broadcast::channel(64);
            Arc::new(Self {
                st: Mutex::new(FakeState {
                    adapter,
                    devices: Vec::new(),
                    endpoint: false,
                    gate: None,
                    trusted: Vec::new(),
                    blocked: false,
                    refuse_register: false,
                    refuse_agent: false,
                    refuse_discoverable: false,
                    calls: Vec::new(),
                    remove_asked: Vec::new(),
                    refuse_acquire: false,
                    acquired: Vec::new(),
                    released: Vec::new(),
                    links: std::collections::HashMap::new(),
                }),
                tx,
            })
        }

        pub(crate) fn send(&self, e: Event) {
            let _ = self.tx.send(e);
        }

        pub(crate) fn calls(&self) -> Vec<String> {
            self.st.lock().unwrap().calls.clone()
        }

        pub(crate) fn adapter_now(&self) -> AdapterInfo {
            self.st.lock().unwrap().adapter.clone().expect("adapter")
        }

        /// A remote device tries to pair. The stack refuses unless the adapter
        /// is pairable; the agent, if it is asked, refuses unless the window
        /// is open. Returns why it was refused.
        pub(crate) fn pair(
            &self,
            address: &str,
            name: &str,
        ) -> Result<(), &'static str> {
            {
                let mut s = self.st.lock().unwrap();
                let a = s.adapter.as_ref().ok_or("no adapter")?;
                if !a.pairable {
                    return Err("the adapter is not pairable");
                }
                if let Some(g) = &s.gate {
                    if !g.is_open() {
                        return Err("the agent rejected the request");
                    }
                }
                s.devices.push(DeviceInfo {
                    address: address.into(),
                    name: name.into(),
                    paired: true,
                    connected: false,
                });
            }
            self.send(Event::Paired(address.into()));
            Ok(())
        }

        pub(crate) fn set_connected(&self, address: &str, connected: bool) {
            for d in self.st.lock().unwrap().devices.iter_mut() {
                if d.address == address {
                    d.connected = connected;
                }
            }
            self.send(Event::Changed);
        }

        /// A source with a transport at `path` that a test drives through the
        /// returned [`Link`].
        pub(crate) fn add_transport(&self, path: &str) -> Link {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            self.st.lock().unwrap().links.insert(path.to_string(), rx);
            Link(tx)
        }

        /// The stack says the transport at `path` is now `state`.
        pub(crate) fn transport_is(&self, path: &str, state: TransportState) {
            self.send(Event::Transport {
                path: path.to_string(),
                state,
            });
        }

        pub(crate) fn add_paired(&self, address: &str, name: &str) {
            self.st.lock().unwrap().devices.push(DeviceInfo {
                address: address.into(),
                name: name.into(),
                paired: true,
                connected: false,
            });
        }
    }

    #[async_trait]
    impl Bluez for FakeBluez {
        async fn adapter(&self) -> Result<AdapterInfo, BtError> {
            self.st
                .lock()
                .unwrap()
                .adapter
                .clone()
                .ok_or(BtError::NoAdapter)
        }
        async fn set_powered(&self, on: bool) -> Result<(), BtError> {
            let mut s = self.st.lock().unwrap();
            if on && s.blocked {
                return Err(BtError::Blocked);
            }
            s.calls.push(format!("powered={on}"));
            s.adapter.as_mut().ok_or(BtError::NoAdapter)?.powered = on;
            Ok(())
        }
        async fn set_discoverable(&self, on: bool) -> Result<(), BtError> {
            let mut s = self.st.lock().unwrap();
            if on && s.refuse_discoverable {
                return Err(BtError::Refused("discoverable".into()));
            }
            s.calls.push(format!("discoverable={on}"));
            s.adapter.as_mut().ok_or(BtError::NoAdapter)?.discoverable = on;
            Ok(())
        }
        async fn set_pairable(&self, on: bool) -> Result<(), BtError> {
            let mut s = self.st.lock().unwrap();
            s.calls.push(format!("pairable={on}"));
            s.adapter.as_mut().ok_or(BtError::NoAdapter)?.pairable = on;
            Ok(())
        }
        async fn set_timeouts(
            &self,
            discoverable: u32,
            pairable: u32,
        ) -> Result<(), BtError> {
            let mut s = self.st.lock().unwrap();
            s.calls.push(format!("timeouts={discoverable},{pairable}"));
            let a = s.adapter.as_mut().ok_or(BtError::NoAdapter)?;
            a.discoverable_timeout = discoverable;
            a.pairable_timeout = pairable;
            Ok(())
        }
        async fn register_endpoint(&self) -> Result<(), BtError> {
            let mut s = self.st.lock().unwrap();
            if s.refuse_register {
                // The stack took the registration but the reply was lost: the
                // endpoint is there and the caller was told it failed.
                s.endpoint = true;
                return Err(BtError::Refused("endpoint".into()));
            }
            s.calls.push("register_endpoint".into());
            s.endpoint = true;
            Ok(())
        }
        async fn unregister_endpoint(&self) {
            let mut s = self.st.lock().unwrap();
            if s.endpoint {
                s.calls.push("unregister_endpoint".into());
            }
            s.endpoint = false;
        }
        async fn register_agent(
            &self,
            gate: Arc<PairingGate>,
        ) -> Result<(), BtError> {
            let mut s = self.st.lock().unwrap();
            if s.refuse_agent {
                return Err(BtError::Refused("agent".into()));
            }
            s.calls.push("register_agent".into());
            s.gate = Some(gate);
            // The rule of the real stack that matters most here: a default
            // agent makes the adapter pairable.
            if let Some(a) = s.adapter.as_mut() {
                a.pairable = true;
            }
            Ok(())
        }
        async fn unregister_agent(&self) {
            let mut s = self.st.lock().unwrap();
            if s.gate.is_some() {
                s.calls.push("unregister_agent".into());
            }
            s.gate = None;
            // ... and without one it is not.
            if let Some(a) = s.adapter.as_mut() {
                a.pairable = false;
            }
        }
        async fn trust(&self, address: &str) -> Result<(), BtError> {
            let mut s = self.st.lock().unwrap();
            if !s.devices.iter().any(|d| d.address == address) {
                return Err(BtError::NotFound);
            }
            s.calls.push(format!("trust={address}"));
            s.trusted.push(address.to_string());
            Ok(())
        }
        async fn devices(&self) -> Result<Vec<DeviceInfo>, BtError> {
            Ok(self.st.lock().unwrap().devices.clone())
        }
        async fn remove_device(&self, address: &str) -> Result<(), BtError> {
            let mut s = self.st.lock().unwrap();
            s.remove_asked.push(address.to_string());
            let before = s.devices.len();
            s.devices.retain(|d| d.address != address);
            if s.devices.len() == before {
                return Err(BtError::NotFound);
            }
            s.calls.push(format!("remove={address}"));
            Ok(())
        }
        async fn open_transport(
            &self,
            path: &str,
        ) -> Result<Box<dyn Transport>, BtError> {
            let mut s = self.st.lock().unwrap();
            if s.refuse_acquire {
                return Err(BtError::Refused("acquire".into()));
            }
            let rx = s.links.remove(path).ok_or(BtError::NotFound)?;
            s.acquired.push(path.to_string());
            Ok(Box::new(FakeTransport(rx)))
        }
        async fn release_transport(&self, path: &str) {
            self.st.lock().unwrap().released.push(path.to_string());
        }
        fn events(&self) -> broadcast::Receiver<Event> {
            self.tx.subscribe()
        }
    }

    /// Hands out one stack, or an error.
    pub(crate) struct FakeConnector {
        pub(crate) target: Mutex<Result<Arc<FakeBluez>, BtError>>,
        pub(crate) connects: std::sync::atomic::AtomicUsize,
    }

    impl FakeConnector {
        pub(crate) fn to(bluez: &Arc<FakeBluez>) -> Arc<Self> {
            Arc::new(Self {
                target: Mutex::new(Ok(bluez.clone())),
                connects: Default::default(),
            })
        }
        pub(crate) fn set(&self, to: Result<Arc<FakeBluez>, BtError>) {
            *self.target.lock().unwrap() = to;
        }
    }

    #[async_trait]
    impl Connector for FakeConnector {
        async fn connect(&self) -> Result<Arc<dyn Bluez>, BtError> {
            self.connects
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &*self.target.lock().unwrap() {
                Ok(b) => Ok(b.clone() as Arc<dyn Bluez>),
                Err(e) => Err(e.clone()),
            }
        }
    }
}
