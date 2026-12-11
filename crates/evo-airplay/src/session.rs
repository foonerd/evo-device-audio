// Copyright (c) 2026 Stefan Arentz; modifications (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0 AND MIT
//! Per-connection AirPlay 2 streaming session: the `SETUP` phases, the bound
//! event/data/control sockets, and acknowledgement of the session control
//! methods. For buffered audio (type 103) the TCP data channel is decrypted,
//! decoded (AAC-LC) and delivered to the host's [`AudioSink`], with session
//! milestones reported as [`Event`]s.

use std::io;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use plist::{Dictionary, Value};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::buffered::{packet_seq, split_blocks, AudioDecryptor};
use crate::decode::{AacDecoder, AlacDecoder, ALAC_FRAMES_PER_PACKET};
use crate::dmap;
use crate::events::{Event, EventSender};
use crate::player::{
    frames_to_duration, Player, PlayerSender, Position, Track, TrackAnchor,
};
use crate::policy::{Admission, SessionGate};
use crate::sink::{AudioSink, SinkFactory};

/// The stream type of buffered audio, in the `type` field of the SETUP
/// `streams` array: a TCP stream of AAC-LC.
const TYPE_BUFFERED: u64 = 103;

/// The other stream type played: realtime audio, a UDP stream of RTP packets
/// in the `type` field of the SETUP `streams` array. Only Apple Lossless
/// (below) is played in it.
const TYPE_REALTIME: u64 = 96;

/// The `audioFormat` of the one realtime format played: Apple Lossless,
/// 44.1 kHz, 16-bit, stereo (the `0x40000` bit of the sender's format mask).
const AUDIO_FORMAT_ALAC_44100_16_2: u64 = 0x40000;

/// Why a `SETUP` could not be completed, and so which answer the sender gets.
#[derive(Debug)]
pub enum SetupError {
    /// The host's gate said no (for instance, a stream is already running).
    /// Answered `453`.
    Refused,
    /// The receiver cannot serve the stream right now (no sink, no port).
    /// Answered `503`.
    Unavailable(String),
    /// The request is malformed or asks for something this receiver does not
    /// do. Answered `400`.
    Invalid(String),
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetupError::Refused => f.write_str("refused by the host"),
            SetupError::Unavailable(why) => write!(f, "unavailable: {why}"),
            SetupError::Invalid(why) => write!(f, "invalid: {why}"),
        }
    }
}

impl std::error::Error for SetupError {}

impl From<io::Error> for SetupError {
    fn from(e: io::Error) -> SetupError {
        if e.kind() == io::ErrorKind::InvalidData {
            SetupError::Invalid(e.to_string())
        } else {
            SetupError::Unavailable(e.to_string())
        }
    }
}

/// `SET_PARAMETER` content type carrying DMAP track metadata.
const DMAP_CONTENT_TYPE: &str = "application/x-dmap-tagged";

pub struct Session {
    /// The address the control connection arrived on — what we bind to and
    /// report back so the sender can reach our channels.
    local_ip: IpAddr,
    /// The interface that address is on, when it is an IPv6 link-local
    /// address (`0` otherwise). Every socket bound on `local_ip` must carry
    /// it: the kernel refuses a link-local bind that names no interface.
    local_scope: u32,
    /// The address the sender connected *from*, reported to the host with
    /// `SessionStarted` (a display shows it, and the host's call back to the
    /// sender uses it).
    peer_ip: IpAddr,
    /// The interface the sender's link-local address is on (`0` otherwise),
    /// reported with it.
    peer_scope: u32,
    tasks: Vec<JoinHandle<()>>,
    /// Captured at SETUP phase 2, for audio decrypt/decode.
    stream_key: Option<Vec<u8>>,
    audio_format: Option<u64>,
    stream_type: Option<u64>,
    /// AirPlay volume in dB (0 = full, −30 ≈ min, −144 = mute).
    volume: f32,
    /// Creates the host's sink at SETUP phase 2.
    sink_factory: SinkFactory,
    /// The host's say over whether a stream may start.
    gate: Arc<dyn SessionGate>,
    /// True from the gate's `Allow` until its `released`.
    admitted: bool,
    /// Where session milestones are reported to the host.
    events: EventSender,
    /// True between `SessionStarted` and `SessionEnded`.
    session_active: bool,
    /// Metadata/artwork that arrived while no session was active (senders
    /// may push them during the handshake, before SETUP phase 2). The
    /// latest of each is latched here and delivered right after
    /// `SessionStarted`, so the host only ever sees them inside a session.
    pending_metadata: Option<Event>,
    pending_artwork: Option<Event>,
    /// The sender's remote control, from its request headers: `(DACP-ID,
    /// Active-Remote)`. Kept for the connection and told to the host at the
    /// start of each session on it.
    remote: Option<(String, String)>,
    /// The tasks of the running stream (its control channel and its audio
    /// reader), ended with the stream. The event channel is not among them:
    /// it belongs to the connection, and a sender may stream again on it.
    stream_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The playback thread, alive for the duration of a stream.
    player: Option<Player>,
    /// What the running realtime stream has done with its packets.
    realtime: Arc<RealtimeStats>,
    /// Whether the running stream is a realtime one.
    stream_realtime: bool,
    /// Control handle for the player (pause/resume, flush) from the RTSP path.
    player_control: Option<PlayerSender>,
    /// `FLUSHBUFFERED` boundary: the reader drops arriving audio packets with
    /// a sequence number below this, discarding buffered-ahead audio on
    /// seek/skip. Self-clearing (consumed when the stream reaches it) and
    /// reset at stream setup — a stale boundary discards wanted audio.
    flush_until_seq: Arc<AtomicU64>,
    /// The current track's extent on the RTP timeline, from the sender's
    /// `progress:` line. Shared with the playback thread, which turns it into
    /// a position that follows the audio.
    track: TrackAnchor,
    /// The title the sender last named for the current track: what another
    /// title is measured against. A stream that ends or is replaced takes it
    /// with the track.
    title: Option<String>,
}

/// A DACP identifier: one to 32 hexadecimal digits.
fn valid_dacp_id(text: &str) -> bool {
    (1..=32).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// An `Active-Remote` value: one to 20 decimal digits.
fn valid_active_remote(text: &str) -> bool {
    (1..=20).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

/// The interface an address is on, when it is an IPv6 link-local address
/// (`fe80::/10`): the address alone does not say which link it is on, so a
/// connection's `SocketAddr` carries the interface index with it. `0` for
/// every other address, which needs none.
pub fn scope_of(addr: &SocketAddr) -> u32 {
    match addr {
        SocketAddr::V6(a) if a.ip().is_unicast_link_local() => a.scope_id(),
        _ => 0,
    }
}

/// `ip` and `port` as a socket address, on the interface `scope` when `ip` is
/// an IPv6 link-local address. Binding to or connecting to such an address
/// without its interface is refused by the kernel.
pub fn scoped(ip: IpAddr, port: u16, scope: u32) -> SocketAddr {
    match ip {
        IpAddr::V6(v6) if v6.is_unicast_link_local() => {
            SocketAddr::V6(SocketAddrV6::new(v6, port, 0, scope))
        }
        other => SocketAddr::new(other, port),
    }
}

impl Session {
    pub fn new(
        local_ip: IpAddr,
        peer_ip: IpAddr,
        sink_factory: SinkFactory,
        gate: Arc<dyn SessionGate>,
        events: EventSender,
    ) -> Session {
        Session {
            local_ip,
            local_scope: 0,
            peer_ip,
            peer_scope: 0,
            tasks: Vec::new(),
            stream_key: None,
            audio_format: None,
            stream_type: None,
            volume: 0.0,
            sink_factory,
            gate,
            admitted: false,
            events,
            session_active: false,
            pending_metadata: None,
            pending_artwork: None,
            remote: None,
            stream_tasks: Vec::new(),
            player: None,
            realtime: Arc::new(RealtimeStats::default()),
            stream_realtime: false,
            player_control: None,
            flush_until_seq: Arc::new(AtomicU64::new(0)),
            track: TrackAnchor::default(),
            title: None,
        }
    }

    /// The interfaces the two addresses are on, for an IPv6 link-local pair
    /// (a connection's own addresses carry them: see [`scope_of`]).
    pub fn with_scopes(mut self, local: u32, peer: u32) -> Session {
        self.local_scope = local;
        self.peer_scope = peer;
        self
    }

    /// Where a socket for this session is bound: the address the control
    /// connection arrived on, on the interface it arrived on, any port.
    fn bind_addr(&self) -> SocketAddr {
        scoped(self.local_ip, 0, self.local_scope)
    }

    /// Report a session milestone; a host that dropped its receiver is fine.
    fn send_event(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Handle a `SETUP` request. Returns the response plist bytes. Phase 1
    /// (no `streams`) sets up the event/timing channels; phase 2 (`streams`
    /// array) sets up the audio data/control channels.
    pub async fn handle_setup(
        &mut self,
        body: &[u8],
    ) -> Result<Vec<u8>, SetupError> {
        let request = crate::bplist::parse(body).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "SETUP body is not a binary property list",
            )
        })?;
        let dict = request.as_dictionary().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "SETUP body not a dict")
        })?;

        if let Some(streams) = dict.get("streams").and_then(|v| v.as_array()) {
            self.setup_streams(streams).await
        } else {
            self.setup_timing(dict).await
        }
    }

    /// Phase 1: bind the event channel and report the event/timing ports.
    async fn setup_timing(
        &mut self,
        dict: &Dictionary,
    ) -> Result<Vec<u8>, SetupError> {
        let timing = dict
            .get("timingProtocol")
            .and_then(|v| v.as_string())
            .unwrap_or("(none)");
        debug!("SETUP phase 1: timingProtocol={timing}");

        let listener = TcpListener::bind(self.bind_addr()).await?;
        let event_port = listener.local_addr()?.port();
        debug!("SETUP phase 1: event port {event_port}");
        self.tasks.push(tokio::spawn(event_channel(listener)));

        let self_ip = self.local_ip.to_string();
        let mut peer_info = Dictionary::new();
        peer_info.insert(
            "Addresses".into(),
            Value::Array(vec![Value::String(self_ip.clone())]),
        );
        peer_info.insert("ID".into(), Value::String(self_ip));

        let mut response = Dictionary::new();
        response.insert(
            "eventPort".into(),
            Value::Integer(u64::from(event_port).into()),
        );
        response.insert("timingPort".into(), Value::Integer(0u64.into()));
        response.insert("timingPeerInfo".into(), Value::Dictionary(peer_info));
        Ok(encode_plist(&response)?)
    }

    /// Phase 2: bind the audio data + control channels for stream 0 and report
    /// their ports.
    async fn setup_streams(
        &mut self,
        streams: &[Value],
    ) -> Result<Vec<u8>, SetupError> {
        let stream = streams
            .first()
            .and_then(|v| v.as_dictionary())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty streams array",
                )
            })?;

        let stream_type =
            stream.get("type").and_then(|v| v.as_unsigned_integer());
        self.stream_type = stream_type;
        self.audio_format = stream
            .get("audioFormat")
            .and_then(|v| v.as_unsigned_integer());
        self.stream_key = stream
            .get("shk")
            .and_then(|v| v.as_data())
            .map(<[u8]>::to_vec);
        let spf = stream.get("spf").and_then(|v| v.as_unsigned_integer());
        debug!(
            "SETUP phase 2: type={stream_type:?} audioFormat={:?} spf={spf:?} shk={}",
            self.audio_format,
            self.stream_key.as_ref().map_or(0, Vec::len)
        );

        // Only buffered audio (type 103) is played: a TCP data channel that
        // is decrypted, decoded and delivered to the sink. A stream this
        // receiver cannot play is refused, never accepted and silenced.
        // Realtime audio is played in one format only: 44.1 kHz 16-bit stereo
        // Apple Lossless, 352 frames to a packet. Anything else is refused as
        // before, whatever its type.
        let realtime = stream_type == Some(TYPE_REALTIME)
            && self.audio_format == Some(AUDIO_FORMAT_ALAC_44100_16_2)
            && spf == Some(u64::from(ALAC_FRAMES_PER_PACKET));
        if stream_type != Some(TYPE_BUFFERED) && !realtime {
            // Say what was asked for: the format and the frame size choose
            // the decoder. The key itself is never named, only its length.
            let format = self
                .audio_format
                .map_or_else(|| "absent".to_string(), |f| format!("{f:#x}"));
            let frame =
                spf.map_or_else(|| "absent".to_string(), |n| n.to_string());
            let key_len = self.stream_key.as_ref().map_or(0, Vec::len);
            return Err(SetupError::Invalid(format!(
                "stream type {stream_type:?} is not supported; only buffered \
                 audio ({TYPE_BUFFERED}) and realtime Apple Lossless \
                 ({TYPE_REALTIME}, audioFormat \
                 {AUDIO_FORMAT_ALAC_44100_16_2:#x}, spf \
                 {ALAC_FRAMES_PER_PACKET}) are played \
                 (audioFormat={format} spf={frame} shk={key_len} bytes)"
            )));
        }

        // Nothing for the stream exists until the host's gate agrees, and the
        // gate is told when a stream it admitted did not get as far as playing.
        self.admit()?;
        let (data_port, control_port) = match self.open_stream(realtime).await {
            Ok(ports) => ports,
            Err(e) => {
                self.release();
                return Err(e);
            }
        };
        debug!(
            "SETUP phase 2: data port {data_port}, control port {control_port}"
        );

        let mut stream_response = Dictionary::new();
        let answered_type = if realtime {
            TYPE_REALTIME
        } else {
            TYPE_BUFFERED
        };
        stream_response
            .insert("type".into(), Value::Integer(answered_type.into()));
        stream_response.insert(
            "dataPort".into(),
            Value::Integer(u64::from(data_port).into()),
        );
        stream_response.insert(
            "controlPort".into(),
            Value::Integer(u64::from(control_port).into()),
        );
        if !realtime {
            // A buffered-audio ring the sender can push ahead into (~8 MB).
            stream_response.insert(
                "audioBufferSize".into(),
                Value::Integer(8_388_608u64.into()),
            );
        }

        let mut response = Dictionary::new();
        response.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream_response)]),
        );
        Ok(encode_plist(&response)?)
    }

    /// Ask the host's gate whether a stream may start; remember the yes so it
    /// is released exactly once.
    fn admit(&mut self) -> Result<(), SetupError> {
        if self.admitted {
            return Ok(());
        }
        match self.gate.admit(self.peer_ip.to_canonical()) {
            Admission::Allow => {
                self.admitted = true;
                Ok(())
            }
            Admission::Refuse => Err(SetupError::Refused),
        }
    }

    /// Tell the gate this session is over, once, if it was admitted.
    fn release(&mut self) {
        if self.admitted {
            self.admitted = false;
            self.gate.released(self.peer_ip.to_canonical());
        }
    }

    /// Bind the control channel and start the buffered pipeline, or the
    /// realtime one. Returns the data and control ports.
    async fn open_stream(
        &mut self,
        realtime: bool,
    ) -> Result<(u16, u16), SetupError> {
        let control = UdpSocket::bind(self.bind_addr()).await?;
        let control_port = control.local_addr()?.port();
        let data_port = if realtime {
            self.start_realtime_audio().await?
        } else {
            self.start_buffered_audio().await?
        };
        self.stream_tasks
            .push(tokio::spawn(audio_channel(control, "control")));
        Ok((data_port, control_port))
    }

    /// Create the host's sink off the async worker; a failure refuses the
    /// stream before anything is announced.
    async fn acquire_sink(
        &self,
        rate: u32,
        channels: u8,
    ) -> Result<Box<dyn AudioSink>, SetupError> {
        let factory = self.sink_factory.clone();
        match tokio::task::spawn_blocking(move || factory(rate, channels)).await
        {
            Ok(Ok(sink)) => Ok(sink),
            Ok(Err(e)) => Err(SetupError::Unavailable(format!(
                "the audio sink could not be created: {e}"
            ))),
            Err(e) => Err(SetupError::Unavailable(format!(
                "the audio sink task failed: {e}"
            ))),
        }
    }

    /// Whether a stream is running: between `SessionStarted` and
    /// `SessionEnded`.
    pub fn is_streaming(&self) -> bool {
        self.session_active
    }

    /// Start the receive → decrypt → decode → play pipeline and bind its TCP
    /// data channel. Returns the bound port. Everything that can fail does so
    /// before the session is announced: the key, the decoder, the sink, the
    /// port.
    async fn start_buffered_audio(&mut self) -> Result<u16, SetupError> {
        let (rate, channels) = aac_params(self.audio_format);
        let decryptor = self
            .stream_key
            .as_deref()
            .and_then(AudioDecryptor::new)
            .ok_or_else(|| {
                SetupError::Invalid(
                    "buffered stream without a valid session key".into(),
                )
            })?;
        let decoder = AacDecoder::new(rate, channels).map_err(|e| {
            SetupError::Unavailable(format!("AAC decoder: {e}"))
        })?;
        let sink = self.acquire_sink(rate, channels).await?;
        let listener = TcpListener::bind(self.bind_addr()).await?;
        let port = listener.local_addr()?.port();

        let sender = self.begin_session(rate, channels, sink);
        let max_queued = crate::player::max_queued_samples(rate, channels);
        self.stream_tasks.push(tokio::spawn(buffered_audio(
            listener,
            decryptor,
            decoder,
            sender,
            max_queued,
            self.flush_until_seq.clone(),
        )));
        debug!("buffered audio: TCP data port {port}, {rate} Hz {channels}ch");
        Ok(port)
    }

    /// Announce the session to the host and start its playback thread on
    /// `sink`: the part of starting a stream that does not depend on how the
    /// audio arrives. Returns the handle the audio is played through.
    fn begin_session(
        &mut self,
        rate: u32,
        channels: u8,
        sink: Box<dyn AudioSink>,
    ) -> PlayerSender {
        // A new stream is a fresh sequence-number epoch: a boundary left over
        // from an earlier stream on this connection would silently discard
        // the new stream's audio (measured at ~47 s in one session).
        self.flush_until_seq.store(0, Ordering::Relaxed);
        let replacing = self.session_active;
        self.session_active = true;
        self.send_event(Event::SessionStarted {
            rate,
            channels,
            peer: self.peer_ip,
            peer_scope: self.peer_scope,
        });
        // Replay metadata/artwork that arrived before the session started, so
        // they land inside it.
        if let Some((dacp_id, active_remote)) = self.remote.clone() {
            self.send_event(Event::Remote {
                dacp_id,
                active_remote,
            });
        }
        let latched =
            [self.pending_metadata.take(), self.pending_artwork.take()];
        for event in latched.into_iter().flatten() {
            self.send_event(event);
        }
        // A stream set up over one that is still running is a new track
        // timeline: drop the extent the running one had, so no position is
        // reported until the sender says where this track starts. An extent
        // that arrived before this stream was set up is this stream's own —
        // the sender names where the track starts and ends, then sets the
        // stream up — and is kept; the extent of a stream that ended went
        // with it (see `close_stream`).
        if replacing {
            *self.track.lock().unwrap_or_else(PoisonError::into_inner) = None;
            self.title = None;
        }
        let position =
            Position::new(rate, self.events.clone(), self.track.clone());
        let player = Player::spawn(sink, Some(position));
        let sender = player.sender();
        self.player_control = Some(player.sender());
        self.player = Some(player);
        sender
    }

    /// Start the realtime pipeline — UDP datagram → decrypt → Apple Lossless
    /// decode → play — and bind its data socket. Returns the bound port.
    /// As for the buffered stream, everything that can fail does so before
    /// the session is announced: the key, the decoder, the sink, the port.
    async fn start_realtime_audio(&mut self) -> Result<u16, SetupError> {
        let (rate, channels) = (44_100, 2);
        let decryptor = self
            .stream_key
            .as_deref()
            .and_then(AudioDecryptor::new)
            .ok_or_else(|| {
                SetupError::Invalid(
                    "realtime stream without a valid session key".into(),
                )
            })?;
        let decoder = AlacDecoder::new().map_err(|e| {
            SetupError::Unavailable(format!("Apple Lossless decoder: {e}"))
        })?;
        let sink = self.acquire_sink(rate, channels).await?;
        let socket = UdpSocket::bind(self.bind_addr()).await?;
        let port = socket.local_addr()?.port();

        let sender = self.begin_session(rate, channels, sink);
        self.realtime = Arc::new(RealtimeStats::default());
        self.stream_realtime = true;
        let max_queued = crate::player::max_queued_samples(rate, channels);
        self.stream_tasks.push(tokio::spawn(realtime_audio(
            socket,
            decryptor,
            decoder,
            sender,
            max_queued,
            self.realtime.clone(),
        )));
        debug!("realtime audio: UDP data port {port}, {rate} Hz {channels}ch");
        Ok(port)
    }

    /// What the running realtime stream has done with the packets it was
    /// sent (all zero when there is none).
    #[cfg(test)]
    pub(crate) fn realtime_counts(&self) -> RealtimeCounts {
        self.realtime.counts()
    }

    /// Say, as a realtime stream ends, how many of its packets were dropped
    /// and why. Silent when it dropped none.
    fn report_realtime(&self) {
        let c = self.realtime.counts();
        let dropped = c.undecryptable + c.undecodable + c.shed;
        if dropped > 0 {
            warn!(
                "realtime audio ended: {} packets received, {} played, \
                 {} dropped ({} did not decrypt, {} did not decode, {} shed)",
                c.received,
                c.played,
                dropped,
                c.undecryptable,
                c.undecodable,
                c.shed
            );
        } else if c.received > 0 {
            debug!(
                "realtime audio ended: {} packets received, all played",
                c.received
            );
        }
    }

    /// Handle `SETRATEANCHORTIME`: the sender's play/pause rate (and the RTP
    /// anchor, which we log). The network-time fields matter only with a PTP
    /// clock, so we ignore them (see notes/milestone-6.md). `rate=0` engages
    /// the pause gate — the player *holds* queued and arriving audio (a
    /// flush-less pause gives no licence to drop anything; the sender expects
    /// it all to still be buffered at resume) — and `rate=1` releases it,
    /// playing the held audio from where playback stopped.
    pub fn set_rate_anchor(&mut self, body: &[u8]) {
        let Some((rate, rtp)) = parse_rate_anchor(body) else {
            warn!("SETRATEANCHORTIME: could not parse body");
            return;
        };
        debug!("SETRATEANCHORTIME rate={rate} rtpTime={rtp}");
        if let Some(ctrl) = &self.player_control {
            ctrl.set_paused(rate == 0);
        }
        self.send_event(Event::Paused(rate == 0));
    }

    /// Whether a realtime stream is running: the one kind of stream a plain
    /// `FLUSH` is answered for.
    pub fn is_realtime(&self) -> bool {
        self.stream_realtime && self.session_active
    }

    /// Handle a plain `FLUSH` on a realtime stream: discard the audio queued
    /// for it that comes before the RTP timestamp the request names (`RTP-Info:
    /// seq=…;rtptime=…`, "all packets up to, but not including, this one"); a
    /// request that names none, or names `0`, discards all that is queued.
    /// Packets that arrive afterwards play. The stream goes on: this is not a
    /// pause, and no position is read from it.
    pub fn flush_realtime(&mut self, rtp_info: Option<&str>) {
        let timestamp = rtp_info.and_then(parse_rtptime).filter(|t| *t != 0);
        match timestamp {
            Some(t) => debug!("FLUSH before RTP timestamp {t}"),
            None => debug!("FLUSH (no RTP timestamp)"),
        }
        if let Some(ctrl) = &self.player_control {
            match timestamp {
                Some(t) => ctrl.flush_before_timestamp(t),
                None => ctrl.flush(None),
            }
        }
        self.send_event(Event::Flushed);
    }

    /// Handle `FLUSHBUFFERED` (seek/skip): discard exactly the audio the
    /// sender names — queued/held packets with a sequence stamp below
    /// `flushUntilSeq`, plus the stale audio still arriving over TCP (the
    /// sender buffers far ahead) — while retaining everything at or after
    /// the boundary. A body without a boundary discards all queued audio.
    pub fn flush(&mut self, body: &[u8]) {
        let boundary = parse_flush_until_seq(body);
        match boundary {
            Some(seq) => {
                self.flush_until_seq.store(seq, Ordering::Relaxed);
                debug!("FLUSHBUFFERED until seq {seq}");
            }
            None => debug!("FLUSHBUFFERED (no seq boundary)"),
        }
        if let Some(ctrl) = &self.player_control {
            ctrl.flush(boundary);
        }
        self.send_event(Event::Flushed);
    }

    /// Answer a `GET_PARAMETER` query. A sender asks `volume\r\n` during setup
    /// and expects `volume: <dB>\r\n` back (an empty response makes it abort).
    pub fn get_parameter(&self, body: &[u8]) -> Vec<u8> {
        let query = String::from_utf8_lossy(body);
        if query.trim() == "volume" {
            format!("volume: {:.6}\r\n", self.volume).into_bytes()
        } else {
            debug!("GET_PARAMETER for unknown parameter: {query:?}");
            Vec::new()
        }
    }

    /// Apply a `SET_PARAMETER` body, dispatched on its `Content-Type`:
    /// DMAP track metadata, cover art, or (the default) `text/parameters`
    /// lines — currently the volume.
    pub fn set_parameter(&mut self, content_type: Option<&str>, body: &[u8]) {
        // Strip any parameters ("; charset=...") from the media type.
        let media_type =
            content_type.map(|ct| ct.split(';').next().unwrap_or(ct).trim());
        match media_type {
            Some(ct) if ct.eq_ignore_ascii_case(DMAP_CONTENT_TYPE) => {
                self.set_metadata(body)
            }
            Some(ct)
                if ct
                    .get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case("image/")) =>
            {
                self.set_artwork(ct, body)
            }
            _ => self.set_text_parameters(body),
        }
    }

    /// The `text/parameters` flavor: the volume line, and the sender's
    /// position report. The volume (dB) is recorded (to answer
    /// `GET_PARAMETER`) and reported to the host, which owns the gain path.
    fn set_text_parameters(&mut self, body: &[u8]) {
        let text = String::from_utf8_lossy(body);
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("volume:") {
                // A number the host can use: AirPlay volume runs from 0 dB
                // (full) down to -144 dB (mute). "NaN" and "inf" parse as
                // floats and are not volumes.
                if let Some(db) =
                    v.trim().parse::<f32>().ok().filter(|db| db.is_finite())
                {
                    let db = db.clamp(-144.0, 0.0);
                    self.volume = db;
                    debug!("SET_PARAMETER volume {db} dB");
                    self.send_event(Event::Volume { db });
                }
            } else if let Some(v) = line.strip_prefix("progress:") {
                self.set_progress(v.trim());
            }
        }
    }

    /// `progress: <start>/<current>/<end>` — three RTP timestamps naming the
    /// current track's extent and the sender's idea of the position.
    ///
    /// The extent is what matters: it is handed to the playback thread, which
    /// turns the audio it plays into a running position. The sender's own
    /// `current` is reported once here (it is right at track start, which is
    /// essentially the only time this line arrives) and never extrapolated
    /// from.
    fn set_progress(&mut self, value: &str) {
        let mut parts = value.split('/').map(|p| p.trim().parse::<u32>());
        let (Some(Ok(start)), Some(Ok(current)), Some(Ok(end)), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            debug!("SET_PARAMETER progress: unparseable value {value:?}");
            return;
        };
        *self.track.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Track { start, end });
        if !self.session_active {
            return; // a position without a stream means nothing
        }
        let (rate, _) = aac_params(self.audio_format);
        // A seek can put `current` before `start`, and the timestamps wrap;
        // saturating subtraction keeps both readings sane rather than
        // reporting a position of ~27 hours.
        let elapsed = frames_to_duration(current.saturating_sub(start), rate);
        let duration = frames_to_duration(end.saturating_sub(start), rate);
        debug!(
            "SET_PARAMETER progress {:.1}s / {:.1}s",
            elapsed.as_secs_f32(),
            duration.as_secs_f32()
        );
        self.send_event(Event::Progress { elapsed, duration });
    }

    /// DMAP track metadata. Metadata is decoration: an unparseable payload
    /// is dropped with a debug log, never an error to the sender.
    fn set_metadata(&mut self, body: &[u8]) {
        let Some(meta) = dmap::parse(body) else {
            debug!(
                "SET_PARAMETER metadata: unrecognized DMAP payload ({} bytes)",
                body.len()
            );
            return;
        };
        debug!(
            "SET_PARAMETER metadata: title={:?} artist={:?} album={:?}",
            meta.title, meta.artist, meta.album
        );
        // A different title is another track, and the extent the sender gave
        // for the last one is not its: the position follows the audio
        // against that extent, so it would go on reporting the old length.
        // The sender names a later track's extent after its title. A first
        // title, the same title again and a statement with no title are not
        // another track.
        let another_track = matches!(
            (&self.title, &meta.title),
            (Some(last), Some(said)) if last != said
        );
        self.title.clone_from(&meta.title);
        if another_track {
            *self.track.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        self.send_session_event(Event::Metadata {
            title: meta.title,
            artist: meta.artist,
            album: meta.album,
        });
    }

    /// Cover art, forwarded as-is (`image/none`/empty means cleared).
    fn set_artwork(&mut self, content_type: &str, body: &[u8]) {
        debug!(
            "SET_PARAMETER artwork: {content_type}, {} bytes",
            body.len()
        );
        self.send_session_event(Event::Artwork {
            content_type: content_type.to_string(),
            data: body.to_vec(),
        });
    }

    /// Deliver an event the host expects only inside a session; before
    /// `SessionStarted` it is latched (latest wins) and replayed once the
    /// session starts.
    fn send_session_event(&mut self, event: Event) {
        if self.session_active {
            self.send_event(event);
        } else if matches!(event, Event::Artwork { .. }) {
            self.pending_artwork = Some(event);
        } else {
            self.pending_metadata = Some(event);
        }
    }

    /// Note the headers by which a sender says where its remote control is.
    /// A value that is not what it should be is ignored, and so is a header
    /// without its partner: the pair is used to build a service name and a
    /// request header, so nothing else may pass through.
    pub fn note_remote(
        &mut self,
        dacp_id: Option<&str>,
        active_remote: Option<&str>,
    ) {
        let (Some(dacp_id), Some(active_remote)) = (dacp_id, active_remote)
        else {
            return;
        };
        let (dacp_id, active_remote) = (dacp_id.trim(), active_remote.trim());
        if !valid_dacp_id(dacp_id) || !valid_active_remote(active_remote) {
            return;
        }
        let now = (dacp_id.to_string(), active_remote.to_string());
        if self.remote.as_ref() == Some(&now) {
            return;
        }
        self.remote = Some(now.clone());
        // Inside a session the host is told now; before one, at its start.
        if self.session_active {
            self.send_event(Event::Remote {
                dacp_id: now.0,
                active_remote: now.1,
            });
        }
    }

    /// Acknowledge a session control method that needs no body.
    pub fn ack(&self, method: &str) {
        debug!("ack {method}");
    }

    /// Handle `TEARDOWN`: the sender is done with the stream.
    ///
    /// The stream is closed now, not when the connection is: its sink is
    /// closed and the host's gate released, so the device is free for the
    /// next stream even if the sender keeps this connection open.
    pub fn teardown(&mut self) {
        debug!("ack TEARDOWN");
        self.close_stream();
    }

    /// End the running stream, if there is one: tell the host, stop its
    /// tasks, and hand its sink and the gate to a thread that closes the sink
    /// first and then releases the gate. The playback thread is joined off
    /// the async worker, and the gate is told only once the sink is closed: a
    /// next stream must never find the device still held by this one. A sink
    /// that ignores its stop signal delays the release; it cannot stall the
    /// runtime.
    fn close_stream(&mut self) {
        self.stream_realtime = false;
        self.report_realtime();
        self.realtime = Arc::new(RealtimeStats::default());
        self.end_session();
        // the track that stream played is over: its extent is not the next
        // one's
        *self.track.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.title = None;
        for task in self.stream_tasks.drain(..) {
            task.abort();
        }
        self.player_control = None;
        let player = self.player.take();
        let release = if self.admitted {
            self.admitted = false;
            Some((self.gate.clone(), self.peer_ip.to_canonical()))
        } else {
            None
        };
        if player.is_none() && release.is_none() {
            return;
        }
        let work: Arc<Mutex<Option<Finish>>> =
            Arc::new(Mutex::new(Some((player, release))));
        let for_thread = work.clone();
        let spawned = std::thread::Builder::new()
            .name("airplay-session-end".into())
            .spawn(move || finish(&for_thread));
        if spawned.is_err() {
            finish(&work);
        }
    }

    /// Report `SessionEnded` once per started session.
    fn end_session(&mut self) {
        if self.session_active {
            self.session_active = false;
            self.send_event(Event::SessionEnded);
        }
    }
}

/// What a finished session still owes: its playback thread to join and its
/// gate to release, in that order.
type Finish = (Option<Player>, Option<(Arc<dyn SessionGate>, IpAddr)>);

impl Drop for Session {
    fn drop(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.close_stream();
    }
}

/// Close the sink, then release the gate. Runs once: whichever of the end
/// thread and the inline fallback gets there first takes the work.
fn finish(work: &Mutex<Option<Finish>>) {
    let taken = work.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some((player, release)) = taken {
        drop(player);
        if let Some((gate, peer)) = release {
            gate.released(peer);
        }
    }
}

fn encode_plist(dict: &Dictionary) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    Value::Dictionary(dict.clone())
        .to_writer_binary(&mut buf)
        .map_err(|e| io::Error::other(format!("plist encode: {e}")))?;
    Ok(buf)
}

/// Accept the sender's event channel and drain it (we don't emit events for
/// basic playback). Keeps the AirPlay session healthy.
async fn event_channel(listener: TcpListener) {
    let Ok((mut stream, peer)) = listener.accept().await else {
        return;
    };
    debug!("event channel connected from {peer}");
    let mut buf = [0u8; 4096];
    use tokio::io::AsyncReadExt;
    while let Ok(n) = stream.read(&mut buf).await {
        if n == 0 {
            break;
        }
        debug!("event: {n} bytes");
    }
}

/// Receive and log packets on a realtime/control UDP socket.
async fn audio_channel(socket: UdpSocket, label: &'static str) {
    let mut buf = vec![0u8; 16 * 1024];
    let mut count: u64 = 0;
    loop {
        match socket.recv(&mut buf).await {
            Ok(n) => {
                count += 1;
                if count <= 3 || count % 250 == 0 {
                    debug!("{label}: {count} packets, last {n} bytes");
                }
            }
            Err(e) => {
                warn!("{label} socket error: {e}");
                return;
            }
        }
    }
}

/// Decode parameters for the buffered stream. AirPlay 2 buffered audio is
/// AAC-LC 44.1 kHz stereo (audioFormat bit `0x400000`); other formats aren't
/// negotiated yet, so default to that.
fn aac_params(_audio_format: Option<u64>) -> (u32, u8) {
    (44100, 2)
}

/// Parse a `SETRATEANCHORTIME` plist into `(rate, rtpTime)`. `rate` is 0
/// (pause) or 1 (play); `rtpTime` is the anchor timestamp.
pub(crate) fn parse_rate_anchor(body: &[u8]) -> Option<(u64, u64)> {
    let value = crate::bplist::parse(body)?;
    let dict = value.as_dictionary()?;
    let rate = dict.get("rate").and_then(int_field)?;
    let rtp = dict.get("rtpTime").and_then(int_field).unwrap_or(0);
    Some((rate, rtp))
}

/// Read an integer plist field whether it was encoded signed or unsigned.
fn int_field(v: &Value) -> Option<u64> {
    v.as_unsigned_integer()
        .or_else(|| v.as_signed_integer().map(|s| s as u64))
}

/// The `rtptime` of an `RTP-Info` header (`seq=1234;rtptime=567890`): an
/// unsigned 32-bit number. `None` when there is none or it is not one.
pub(crate) fn parse_rtptime(header: &str) -> Option<u32> {
    let rest = &header[header.find("rtptime=")? + "rtptime=".len()..];
    let digits: String =
        rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Parse a `FLUSHBUFFERED` plist for its `flushUntilSeq` boundary (drop all
/// packets with a lower sequence number).
pub(crate) fn parse_flush_until_seq(body: &[u8]) -> Option<u64> {
    let value = crate::bplist::parse(body)?;
    value
        .as_dictionary()?
        .get("flushUntilSeq")
        .and_then(int_field)
}

/// The buffered-audio pipeline: accept the sender's TCP connection, frame the
/// stream into packets, decrypt each, decode the AAC, and hand PCM to the
/// player.
async fn buffered_audio(
    listener: TcpListener,
    decryptor: AudioDecryptor,
    mut decoder: AacDecoder,
    player: PlayerSender,
    max_queued: usize,
    flush_until_seq: Arc<AtomicU64>,
) {
    let Ok((mut stream, peer)) = listener.accept().await else {
        return;
    };
    debug!("buffered audio connected from {peer}");

    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut decrypt_failures: u64 = 0;
    let mut skipped: u64 = 0;
    loop {
        // Backpressure: if the player's queue is full, stop reading so the
        // Mac's TCP send blocks. This bounds latency/memory without a clock —
        // the sound card's drain rate sets the pace.
        while player.pending_samples() > max_queued {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                let (packets, used) = split_blocks(&buf);
                let owned: Vec<Vec<u8>> =
                    packets.iter().map(|p| p.to_vec()).collect();
                buf.drain(..used);
                for packet in owned {
                    // Drop buffered-ahead audio below the flush boundary using
                    // the plaintext seq — cheap, no decrypt/decode. This is how
                    // seek/skip discards the old track still in the socket.
                    if let Some(seq) = packet_seq(&packet) {
                        if skip_before_boundary(&flush_until_seq, seq) {
                            skipped += 1;
                            if skipped <= 3 || skipped % 2000 == 0 {
                                debug!("buffered audio: skipping seq {seq}");
                            }
                            continue;
                        }
                    }
                    let Some(audio) = decryptor.decrypt(&packet) else {
                        decrypt_failures += 1;
                        if decrypt_failures <= 3 {
                            debug!("buffered audio: packet decrypt failed");
                        }
                        continue;
                    };
                    match decoder.decode(&audio.payload) {
                        Ok(pcm) if !pcm.is_empty() => player.play(
                            u64::from(audio.seq),
                            audio.timestamp,
                            pcm,
                        ),
                        Ok(_) => {}
                        Err(e) => debug!("buffered audio: decode error: {e}"),
                    }
                }
            }
            Err(e) => {
                warn!("buffered audio read error: {e}");
                break;
            }
        }
    }
    debug!("buffered audio disconnected ({decrypt_failures} decrypt failures, {skipped} skipped)");
}

/// What the realtime stream has done with the datagrams it was sent.
#[derive(Debug, Default)]
struct RealtimeStats {
    received: AtomicU64,
    played: AtomicU64,
    undecryptable: AtomicU64,
    undecodable: AtomicU64,
    shed: AtomicU64,
}

/// A snapshot of [`RealtimeStats`]: every datagram received is one of played,
/// undecryptable (it did not open with the stream's key), undecodable (it
/// opened and was not a good Apple Lossless packet) or shed (the player was
/// too far behind to take it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RealtimeCounts {
    /// Datagrams that arrived.
    pub received: u64,
    /// Packets decoded and handed to the player.
    pub played: u64,
    /// Datagrams dropped because they did not decrypt.
    pub undecryptable: u64,
    /// Packets dropped because they did not decode.
    pub undecodable: u64,
    /// Packets dropped because the player's queue was full.
    pub shed: u64,
}

impl RealtimeStats {
    fn counts(&self) -> RealtimeCounts {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        RealtimeCounts {
            received: get(&self.received),
            played: get(&self.played),
            undecryptable: get(&self.undecryptable),
            undecodable: get(&self.undecodable),
            shed: get(&self.shed),
        }
    }
}

/// The realtime-audio pipeline: take each UDP datagram the sender sends to
/// the data port, open it with the stream key, decode the Apple Lossless
/// frame, and hand the PCM to the player in the order the datagrams arrive.
/// There is no clock and no reordering: the sender sends at the rate it
/// plays. A datagram that does not open or decode is dropped and counted, and
/// when the player's queue is full the packet is shed rather than waited for,
/// which would only delay everything after it.
async fn realtime_audio(
    socket: UdpSocket,
    decryptor: AudioDecryptor,
    mut decoder: AlacDecoder,
    player: PlayerSender,
    max_queued: usize,
    stats: Arc<RealtimeStats>,
) {
    let mut datagram = vec![0u8; 4096];
    loop {
        let n = match socket.recv(&mut datagram).await {
            Ok(n) => n,
            Err(e) => {
                warn!("realtime audio socket error: {e}");
                return;
            }
        };
        let received = stats.received.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(audio) = decryptor.decrypt_realtime(&datagram[..n]) else {
            let dropped =
                stats.undecryptable.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped <= 3 || dropped % 250 == 0 {
                debug!("realtime audio: {dropped} datagrams did not decrypt");
            }
            continue;
        };
        match decoder.decode(&audio.payload) {
            Ok(pcm) if !pcm.is_empty() => {
                if player.pending_samples() > max_queued {
                    let shed = stats.shed.fetch_add(1, Ordering::Relaxed) + 1;
                    if shed <= 3 || shed % 250 == 0 {
                        debug!("realtime audio: {shed} packets shed");
                    }
                } else {
                    player.play(u64::from(audio.seq), audio.timestamp, pcm);
                    stats.played.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(_) => {}
            Err(e) => {
                let dropped =
                    stats.undecodable.fetch_add(1, Ordering::Relaxed) + 1;
                if dropped <= 3 || dropped % 250 == 0 {
                    debug!("realtime audio: decode error ({dropped}): {e}");
                }
            }
        }
        if received == 1 {
            debug!("realtime audio: first datagram, {n} bytes");
        }
    }
}

/// The `FLUSHBUFFERED` discard filter for still-arriving packets: skip while
/// `seq` is below the boundary, and **clear the boundary the moment the
/// stream reaches it** — the flush is then complete. A boundary that outlived
/// its flush measurably discarded ~47 s of re-sent audio in one session
/// (see plans/20260801-02-pause-resume-hold.md).
fn skip_before_boundary(flush_until_seq: &AtomicU64, seq: u32) -> bool {
    let boundary = flush_until_seq.load(Ordering::Relaxed);
    if boundary == 0 {
        return false;
    }
    if u64::from(seq) < boundary {
        return true;
    }
    // Reached the flush target: consume the boundary so later audio — even a
    // re-send epoch with lower sequence numbers — plays. A concurrent newer
    // flush wins the exchange and stays in place.
    let _ = flush_until_seq.compare_exchange(
        boundary,
        0,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::AlacDecoder;
    use std::net::Ipv4Addr;
    use tokio::sync::mpsc::UnboundedReceiver;

    fn local() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    /// The address a test "sender" connects from.
    fn peer() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42))
    }

    #[test]
    fn a_link_local_address_keeps_its_interface_and_no_other_address_gets_one()
    {
        let ll: std::net::Ipv6Addr =
            "fe80::8b1:66a7:b769:b7ef".parse().unwrap();
        // what a connection's own address says about its interface
        let on_link = SocketAddr::V6(SocketAddrV6::new(ll, 7000, 0, 3));
        assert_eq!(scope_of(&on_link), 3);
        let global: std::net::Ipv6Addr = "2001:db8::1".parse().unwrap();
        let g = SocketAddr::V6(SocketAddrV6::new(global, 7000, 0, 3));
        assert_eq!(scope_of(&g), 0, "only a link-local address needs one");
        let v4: SocketAddr = "192.168.1.24:7000".parse().unwrap();
        assert_eq!(scope_of(&v4), 0);
        // what a socket is bound to
        let bound = scoped(IpAddr::V6(ll), 0, 3);
        let SocketAddr::V6(bound) = bound else {
            panic!("an IPv6 address stays IPv6")
        };
        assert_eq!((*bound.ip(), bound.port(), bound.scope_id()), (ll, 0, 3));
        assert_eq!(
            scoped(IpAddr::V6(global), 0, 3),
            SocketAddr::new(IpAddr::V6(global), 0)
        );
        let mapped: IpAddr = "::ffff:192.168.1.24".parse().unwrap();
        assert_eq!(scoped(mapped, 0, 0), SocketAddr::new(mapped, 0));
        assert_eq!(
            scoped(v4.ip(), 9, 0),
            SocketAddr::new(v4.ip(), 9),
            "an IPv4 address is as it was"
        );
    }

    #[test]
    fn the_session_binds_on_the_interface_the_connection_arrived_on() {
        let ll: std::net::Ipv6Addr = "fe80::1".parse().unwrap();
        let (mut session, _events) = session();
        session.local_ip = IpAddr::V6(ll);
        let session = session.with_scopes(5, 6);
        let SocketAddr::V6(addr) = session.bind_addr() else {
            panic!("IPv6")
        };
        assert_eq!((addr.scope_id(), addr.port()), (5, 0));
        assert_eq!(session.peer_scope, 6);
    }

    struct TestSink;

    impl AudioSink for TestSink {
        fn write(&mut self, _pcm: &[i16]) {}
        fn flush(&mut self) {}
    }

    /// A session wired to a discarding sink, plus the host's event receiver.
    fn session() -> (Session, UnboundedReceiver<Event>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let factory: SinkFactory = Arc::new(|_, _| Ok(Box::new(TestSink)));
        let gate = Arc::new(crate::policy::SingleSession::new());
        (Session::new(local(), peer(), factory, gate, tx), rx)
    }

    #[tokio::test]
    async fn phase1_response_has_event_and_timing_ports() {
        let (mut session, _events) = session();
        // Minimal phase-1 plist: timingProtocol=PTP, no streams.
        let mut dict = Dictionary::new();
        dict.insert("timingProtocol".into(), Value::String("PTP".into()));
        let body = encode_plist(&dict).unwrap();

        let response = session.handle_setup(&body).await.unwrap();
        let value = Value::from_reader(io::Cursor::new(response)).unwrap();
        let d = value.as_dictionary().unwrap();
        assert!(d.get("eventPort").unwrap().as_unsigned_integer().unwrap() > 0);
        assert_eq!(d.get("timingPort").unwrap().as_unsigned_integer(), Some(0));
        assert!(d.get("timingPeerInfo").unwrap().as_dictionary().is_some());
    }

    #[tokio::test]
    async fn phase2_response_binds_ports_and_echoes_type() {
        let (mut session, mut events) = session();
        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(TYPE_BUFFERED.into()));
        stream.insert("audioFormat".into(), Value::Integer(0x400000u64.into()));
        stream.insert("shk".into(), Value::Data(vec![7u8; 32]));
        let mut dict = Dictionary::new();
        dict.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let body = encode_plist(&dict).unwrap();

        let response = session.handle_setup(&body).await.unwrap();
        let value = Value::from_reader(io::Cursor::new(response)).unwrap();
        let streams = value
            .as_dictionary()
            .unwrap()
            .get("streams")
            .unwrap()
            .as_array()
            .unwrap();
        let s = streams[0].as_dictionary().unwrap();
        assert_eq!(
            s.get("type").unwrap().as_unsigned_integer(),
            Some(TYPE_BUFFERED)
        );
        assert!(s.get("dataPort").unwrap().as_unsigned_integer().unwrap() > 0);
        assert!(
            s.get("controlPort").unwrap().as_unsigned_integer().unwrap() > 0
        );
        assert!(s.get("audioBufferSize").is_some());
        assert_eq!(session.stream_key, Some(vec![7u8; 32]));

        // The host learned the stream started, with the negotiated format.
        assert_eq!(
            events.try_recv(),
            Ok(Event::SessionStarted {
                rate: 44100,
                channels: 2,
                peer: peer(),
                peer_scope: 0,
            })
        );

        // Dropping the session (connection closed) ends it exactly once.
        drop(session);
        assert_eq!(events.try_recv(), Ok(Event::SessionEnded));
        assert!(events.try_recv().is_err());
    }

    /// A phase-2 SETUP body for one stream, with the fields given.
    fn stream_setup(
        stream_type: u64,
        audio_format: Option<u64>,
        spf: Option<u64>,
        shk: Option<Vec<u8>>,
    ) -> Vec<u8> {
        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(stream_type.into()));
        if let Some(f) = audio_format {
            stream.insert("audioFormat".into(), Value::Integer(f.into()));
        }
        if let Some(n) = spf {
            stream.insert("spf".into(), Value::Integer(n.into()));
        }
        if let Some(k) = shk {
            stream.insert("shk".into(), Value::Data(k));
        }
        let mut dict = Dictionary::new();
        dict.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        encode_plist(&dict).unwrap()
    }

    #[tokio::test]
    async fn a_refused_stream_says_what_the_sender_asked_for_and_never_its_key()
    {
        // what the refusal says is what is logged: the decoder is chosen by
        // the format and the frame size, so they are named; the key is not
        let (mut session, mut events) = session();
        let body =
            stream_setup(96, Some(0x40000), Some(480), Some(vec![0xAB; 32]));
        let Err(SetupError::Invalid(why)) = session.handle_setup(&body).await
        else {
            panic!("a realtime stream is refused as invalid")
        };
        assert!(
            why.contains("stream type Some(96) is not supported"),
            "{why}"
        );
        assert!(why.contains("audioFormat=0x40000"), "{why}");
        assert!(why.contains("spf=480"), "{why}");
        assert!(why.contains("shk=32 bytes"), "{why}");
        for key in ["171", "abab", "ABAB"] {
            assert!(!why.contains(key), "the key is not named: {why}");
        }
        assert!(!session.is_streaming());
        assert!(events.try_recv().is_err(), "nothing was announced");

        // fields the sender did not send are said to be absent
        let body = stream_setup(96, None, None, None);
        let Err(SetupError::Invalid(why)) = session.handle_setup(&body).await
        else {
            panic!("refused")
        };
        assert!(
            why.contains("audioFormat=absent spf=absent shk=0 bytes"),
            "{why}"
        );
    }

    /// A capturing sink: everything the player writes, in order.
    struct Capture(Arc<Mutex<Vec<i16>>>);

    impl AudioSink for Capture {
        fn write(&mut self, pcm: &[i16]) {
            self.0.lock().unwrap().extend_from_slice(pcm);
        }
        fn flush(&mut self) {}
    }

    /// A session whose sink keeps what it is given.
    fn session_capturing(
    ) -> (Session, UnboundedReceiver<Event>, Arc<Mutex<Vec<i16>>>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let pcm = Arc::new(Mutex::new(Vec::new()));
        let sink = pcm.clone();
        let factory: SinkFactory =
            Arc::new(move |_, _| Ok(Box::new(Capture(sink.clone()))));
        let gate = Arc::new(crate::policy::SingleSession::new());
        (Session::new(local(), peer(), factory, gate, tx), rx, pcm)
    }

    const REALTIME_KEY: [u8; 32] = [0x5a; 32];

    /// One realtime datagram as a sender makes it: RTP header, sealed
    /// payload, nonce suffix.
    fn realtime_datagram(seq: u16, payload: &[u8]) -> Vec<u8> {
        use chacha20poly1305::aead::{Aead, KeyInit, Payload};
        use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
        let mut header = vec![0x80, 0x60];
        header.extend_from_slice(&seq.to_be_bytes());
        header.extend_from_slice(&(u32::from(seq) * 352).to_be_bytes());
        header.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        let nonce8 = (u64::from(seq) + 1).to_le_bytes();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&nonce8);
        let sealed = ChaCha20Poly1305::new(Key::from_slice(&REALTIME_KEY))
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: payload,
                    aad: &header[4..12],
                },
            )
            .unwrap();
        let mut datagram = header;
        datagram.extend_from_slice(&sealed);
        datagram.extend_from_slice(&nonce8);
        datagram
    }

    /// The ports a SETUP answer names for its one stream.
    fn answered_ports(answer: &[u8]) -> (u64, u64, u64, bool) {
        let value = Value::from_reader(io::Cursor::new(answer)).unwrap();
        let stream = value
            .as_dictionary()
            .unwrap()
            .get("streams")
            .unwrap()
            .as_array()
            .unwrap()[0]
            .as_dictionary()
            .unwrap()
            .clone();
        let int = |k: &str| {
            stream
                .get(k)
                .and_then(Value::as_unsigned_integer)
                .unwrap_or(0)
        };
        (
            int("type"),
            int("dataPort"),
            int("controlPort"),
            stream.get("audioBufferSize").is_some(),
        )
    }

    /// Wait for `check`, polling for up to five seconds.
    async fn eventually(mut check: impl FnMut() -> bool) -> bool {
        for _ in 0..250 {
            if check() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_realtime_apple_lossless_stream_is_set_up_decrypted_decoded_and_played(
    ) {
        let (mut session, mut events, pcm) = session_capturing();
        let body = stream_setup(
            96,
            Some(0x40000),
            Some(352),
            Some(REALTIME_KEY.to_vec()),
        );
        let answer = session
            .handle_setup(&body)
            .await
            .expect("realtime Apple Lossless is accepted");
        let (kind, data, control, buffer_ring) = answered_ports(&answer);
        assert_eq!(kind, 96);
        assert!(data > 0 && control > 0 && data != control);
        assert!(!buffer_ring, "a realtime stream has no buffer ring");
        assert_eq!(
            events.try_recv(),
            Ok(Event::SessionStarted {
                rate: 44100,
                channels: 2,
                peer: peer(),
                peer_scope: 0,
            })
        );
        assert!(session.is_streaming());

        // the sender's packets, in order, over UDP to the data port
        let frames = include_bytes!("../tests/data/tone_lr_alac.frames");
        let packets = crate::sender::parse_frames(frames);
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for (i, packet) in packets.iter().take(5).enumerate() {
            let datagram = realtime_datagram(100 + i as u16, packet);
            socket
                .send_to(&datagram, ("127.0.0.1", data as u16))
                .await
                .unwrap();
        }
        let mut reference = AlacDecoder::new().unwrap();
        let want: Vec<i16> = packets
            .iter()
            .take(5)
            .flat_map(|p| reference.decode(p).unwrap())
            .collect();
        assert_eq!(want.len(), 5 * 352 * 2);
        assert!(
            eventually(|| pcm.lock().unwrap().len() >= want.len()).await,
            "the audio reached the sink"
        );
        assert_eq!(*pcm.lock().unwrap(), want, "decoded, in packet order");
    }

    /// Seal `payload` as a realtime datagram with another key.
    fn realtime_datagram_with_key(
        key: &[u8; 32],
        seq: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        use chacha20poly1305::aead::{Aead, KeyInit, Payload};
        use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
        let mut header = vec![0x80, 0x60];
        header.extend_from_slice(&seq.to_be_bytes());
        header.extend_from_slice(&(u32::from(seq) * 352).to_be_bytes());
        header.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        let nonce8 = (u64::from(seq) + 1).to_le_bytes();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&nonce8);
        let sealed = ChaCha20Poly1305::new(Key::from_slice(key))
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: payload,
                    aad: &header[4..12],
                },
            )
            .unwrap();
        let mut datagram = header;
        datagram.extend_from_slice(&sealed);
        datagram.extend_from_slice(&nonce8);
        datagram
    }

    #[tokio::test]
    async fn a_realtime_datagram_that_does_not_open_or_decode_is_dropped_and_counted(
    ) {
        let (mut session, _events, pcm) = session_capturing();
        let body = stream_setup(
            96,
            Some(0x40000),
            Some(352),
            Some(REALTIME_KEY.to_vec()),
        );
        let answer = session.handle_setup(&body).await.unwrap();
        let (_, data, _, _) = answered_ports(&answer);
        let frames = include_bytes!("../tests/data/tone_lr_alac.frames");
        let packets = crate::sender::parse_frames(frames);
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let send = |datagram: Vec<u8>| {
            let socket = &socket;
            async move {
                socket
                    .send_to(&datagram, ("127.0.0.1", data as u16))
                    .await
                    .unwrap();
                // one at a time: the order they arrive in is the order sent
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let noise: Vec<u8> = (0..120u32).map(|i| (i * 7 + 3) as u8).collect();
        send(realtime_datagram(1, packets[0])).await;
        send(realtime_datagram(2, packets[1])).await;
        send(noise.clone()).await; // not sealed at all
        send(realtime_datagram_with_key(&[9; 32], 3, packets[2])).await; // another key
        send(realtime_datagram(4, &noise)).await; // opens, is not a packet
        send(vec![0x80, 0x60, 0, 5]).await; // too short to be anything
        send(realtime_datagram(6, packets[2])).await;
        send(realtime_datagram(7, packets[3])).await;

        let mut reference = AlacDecoder::new().unwrap();
        let want: Vec<i16> = [0, 1, 2, 3]
            .iter()
            .flat_map(|&i| reference.decode(packets[i]).unwrap())
            .collect();
        assert!(
            eventually(|| pcm.lock().unwrap().len() >= want.len()).await,
            "the good packets played"
        );
        assert_eq!(*pcm.lock().unwrap(), want, "only the good ones, in order");
        assert_eq!(
            session.realtime_counts(),
            RealtimeCounts {
                received: 8,
                played: 4,
                undecryptable: 3,
                undecodable: 1,
                shed: 0,
            }
        );
        assert!(session.is_streaming(), "a bad datagram ends nothing");
    }

    #[tokio::test]
    async fn a_realtime_packet_is_shed_when_the_player_is_far_behind() {
        // a sink that does not take what it is given until it is let go
        struct Held(Arc<std::sync::atomic::AtomicBool>);
        impl AudioSink for Held {
            fn write(&mut self, _pcm: &[i16]) {
                while !self.0.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            fn flush(&mut self) {}
            fn stop_signal(
                &self,
            ) -> Option<Arc<std::sync::atomic::AtomicBool>> {
                Some(self.0.clone())
            }
        }
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = release.clone();
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        let factory: SinkFactory =
            Arc::new(move |_, _| Ok(Box::new(Held(held.clone()))));
        let gate = Arc::new(crate::policy::SingleSession::new());
        let mut session = Session::new(local(), peer(), factory, gate, tx);
        let body = stream_setup(
            96,
            Some(0x40000),
            Some(352),
            Some(REALTIME_KEY.to_vec()),
        );
        let answer = session.handle_setup(&body).await.unwrap();
        let (_, data, _, _) = answered_ports(&answer);
        let frames = include_bytes!("../tests/data/tone_lr_alac.frames");
        let packets = crate::sender::parse_frames(frames);
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // two seconds of queue is 250 packets: send all 375 and more
        for i in 0..375u16 {
            let datagram = realtime_datagram(i, packets[usize::from(i)]);
            socket
                .send_to(&datagram, ("127.0.0.1", data as u16))
                .await
                .unwrap();
            if i % 25 == 24 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        // (loopback UDP is not guaranteed to deliver a burst: wait for most
        // of them, then account for every one that did arrive)
        assert!(
            eventually(|| session.realtime_counts().received >= 300).await,
            "most arrived: {:?}",
            session.realtime_counts()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let c = session.realtime_counts();
        assert!(c.shed > 0, "the late ones were shed: {c:?}");
        assert_eq!(c.played + c.shed, c.received, "{c:?}");
        assert_eq!(c.undecryptable + c.undecodable, 0);
        release.store(true, Ordering::Release);
    }

    /// The sender's `progress:` line for a track of `seconds` that starts at
    /// RTP timestamp `start`, with the sender at its beginning.
    fn progress_line(start: u32, seconds: u32) -> Vec<u8> {
        format!("progress: {start}/{start}/{}\r\n", start + seconds * 44_100)
            .into_bytes()
    }

    /// Set a realtime stream up in `session`: the socket to send from and the
    /// port its packets go to.
    async fn open_realtime(session: &mut Session) -> (UdpSocket, u16) {
        let body = stream_setup(
            96,
            Some(0x40000),
            Some(352),
            Some(REALTIME_KEY.to_vec()),
        );
        // the gate is released a moment after a stream ends
        let mut answer = session.handle_setup(&body).await;
        for _ in 0..100 {
            if answer.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            answer = session.handle_setup(&body).await;
        }
        let (_, data, _, _) = answered_ports(&answer.unwrap());
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        (socket, data as u16)
    }

    /// Send `count` packets of the fixture to a stream opened by
    /// [`open_realtime`], the first with sequence number `first` (its RTP
    /// timestamp is `first * 352`).
    async fn send_realtime(
        (socket, port): &(UdpSocket, u16),
        first: u16,
        count: usize,
    ) {
        let frames = include_bytes!("../tests/data/tone_lr_alac.frames");
        let packets = crate::sender::parse_frames(frames);
        for (i, packet) in packets.iter().take(count).enumerate() {
            let datagram = realtime_datagram(first + i as u16, packet);
            socket
                .send_to(&datagram, ("127.0.0.1", *port))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    }

    /// Set a realtime stream up in `session` and send it `count` packets of
    /// the fixture, the first with sequence number `first` (its RTP timestamp
    /// is `first * 352`).
    async fn play_realtime(session: &mut Session, first: u16, count: usize) {
        let stream = open_realtime(session).await;
        send_realtime(&stream, first, count).await;
    }

    /// The durations of the `Progress` events that arrive within `wait`.
    async fn progress_lengths(
        events: &mut UnboundedReceiver<Event>,
        wait: Duration,
    ) -> Vec<Duration> {
        tokio::time::sleep(wait).await;
        let mut lengths = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let Event::Progress { duration, .. } = event {
                lengths.push(duration);
            }
        }
        lengths
    }

    #[tokio::test]
    async fn a_track_extent_sent_before_the_stream_starts_is_kept_and_its_length_reported(
    ) {
        let (mut session, mut events, _pcm) = session_capturing();
        // the sender says where the track starts and ends, a track of 200 s,
        // and only then sets the stream up
        session.set_parameter(Some("text/parameters"), &progress_line(0, 200));
        play_realtime(&mut session, 100, 8).await;
        let lengths =
            progress_lengths(&mut events, Duration::from_millis(400)).await;
        assert!(
            lengths.contains(&Duration::from_secs(200)),
            "the length of the track is reported as the audio plays: {lengths:?}"
        );
        assert!(
            lengths.iter().all(|l| *l == Duration::from_secs(200)),
            "{lengths:?}"
        );
    }

    #[tokio::test]
    async fn a_stream_the_sender_gave_no_extent_has_no_length() {
        let (mut session, mut events, _pcm) = session_capturing();
        play_realtime(&mut session, 100, 8).await;
        let lengths =
            progress_lengths(&mut events, Duration::from_millis(400)).await;
        assert!(lengths.is_empty(), "no length is invented: {lengths:?}");
    }

    #[tokio::test]
    async fn the_extent_of_a_stream_that_ended_does_not_carry_over_to_the_next()
    {
        let (mut session, mut events, _pcm) = session_capturing();
        session.set_parameter(Some("text/parameters"), &progress_line(0, 200));
        play_realtime(&mut session, 100, 8).await;
        assert!(!progress_lengths(&mut events, Duration::from_millis(300))
            .await
            .is_empty());
        session.teardown();
        // the next stream, on the same connection, is given no extent
        play_realtime(&mut session, 100, 8).await;
        let lengths =
            progress_lengths(&mut events, Duration::from_millis(400)).await;
        assert!(
            lengths.is_empty(),
            "the last track's length is not this one's: {lengths:?}"
        );
    }

    #[tokio::test]
    async fn an_extent_sent_between_two_streams_is_the_second_ones() {
        let (mut session, mut events, _pcm) = session_capturing();
        play_realtime(&mut session, 100, 4).await;
        session.teardown();
        let _ = progress_lengths(&mut events, Duration::from_millis(100)).await;
        // the next track's extent arrives before its stream is set up
        session.set_parameter(Some("text/parameters"), &progress_line(0, 90));
        play_realtime(&mut session, 100, 8).await;
        let lengths =
            progress_lengths(&mut events, Duration::from_millis(400)).await;
        assert!(lengths.contains(&Duration::from_secs(90)), "{lengths:?}");
    }

    #[tokio::test]
    async fn a_stream_set_up_over_a_running_one_does_not_inherit_its_extent() {
        let (mut session, mut events, _pcm) = session_capturing();
        session.set_parameter(Some("text/parameters"), &progress_line(0, 200));
        play_realtime(&mut session, 100, 4).await;
        assert!(!progress_lengths(&mut events, Duration::from_millis(300))
            .await
            .is_empty());
        // a new stream while the first still runs: a new track timeline
        play_realtime(&mut session, 100, 8).await;
        let lengths =
            progress_lengths(&mut events, Duration::from_millis(400)).await;
        assert!(
            lengths.is_empty(),
            "a new stream starts with no extent: {lengths:?}"
        );
    }

    /// A track statement that names no title.
    fn dmap_untitled() -> Vec<u8> {
        dmap_entry(
            b"mlit",
            &[
                dmap_entry(b"asar", b"Artist"),
                dmap_entry(b"asal", b"Album"),
            ]
            .concat(),
        )
    }

    /// A realtime stream playing a track of 200 s titled `title`, whose
    /// length has been reported, and the events drained.
    async fn playing_a_track_of_200_seconds(
        session: &mut Session,
        events: &mut UnboundedReceiver<Event>,
        title: &str,
    ) -> (UdpSocket, u16) {
        session.set_parameter(Some("text/parameters"), &progress_line(0, 200));
        session.set_parameter(Some(DMAP_CONTENT_TYPE), &dmap_track(title));
        let stream = open_realtime(session).await;
        send_realtime(&stream, 100, 4).await;
        let lengths =
            progress_lengths(events, Duration::from_millis(300)).await;
        assert!(lengths.contains(&Duration::from_secs(200)), "{lengths:?}");
        stream
    }

    /// What the stream reports of the track's length once it has played on,
    /// past the next second, after `said` (a statement or two).
    async fn lengths_after(
        session: &mut Session,
        events: &mut UnboundedReceiver<Event>,
        stream: &(UdpSocket, u16),
        said: &[(&str, Vec<u8>)],
    ) -> Vec<Duration> {
        for (content_type, body) in said {
            session.set_parameter(Some(content_type), body);
        }
        // the statements' own events are not the question
        let _ = progress_lengths(events, Duration::from_millis(50)).await;
        send_realtime(stream, 200, 4).await;
        progress_lengths(events, Duration::from_millis(300)).await
    }

    #[tokio::test]
    async fn another_title_ends_the_extent_the_stream_reports() {
        let (mut session, mut events, _pcm) = session_capturing();
        let stream =
            playing_a_track_of_200_seconds(&mut session, &mut events, "One")
                .await;
        let lengths = lengths_after(
            &mut session,
            &mut events,
            &stream,
            &[(DMAP_CONTENT_TYPE, dmap_track("Two"))],
        )
        .await;
        assert!(
            lengths.is_empty(),
            "the last track's length is not the new one's: {lengths:?}"
        );
    }

    #[tokio::test]
    async fn an_extent_sent_after_the_new_title_is_the_new_titles() {
        let (mut session, mut events, _pcm) = session_capturing();
        let stream =
            playing_a_track_of_200_seconds(&mut session, &mut events, "One")
                .await;
        // the next track's extent, on the same timeline
        let next = progress_line(0, 90);
        let lengths = lengths_after(
            &mut session,
            &mut events,
            &stream,
            &[
                (DMAP_CONTENT_TYPE, dmap_track("Two")),
                ("text/parameters", next),
            ],
        )
        .await;
        assert!(lengths.contains(&Duration::from_secs(90)), "{lengths:?}");
        assert!(
            lengths.iter().all(|l| *l == Duration::from_secs(90)),
            "{lengths:?}"
        );
    }

    #[tokio::test]
    async fn the_first_title_keeps_an_extent_sent_before_it() {
        let (mut session, mut events, _pcm) = session_capturing();
        // the length was named, then the first title, then the stream: the
        // title is the track the length belongs to
        let stream =
            playing_a_track_of_200_seconds(&mut session, &mut events, "One")
                .await;
        let lengths =
            lengths_after(&mut session, &mut events, &stream, &[]).await;
        assert!(lengths.contains(&Duration::from_secs(200)), "{lengths:?}");
    }

    #[tokio::test]
    async fn the_same_title_again_keeps_the_extent() {
        let (mut session, mut events, _pcm) = session_capturing();
        let stream =
            playing_a_track_of_200_seconds(&mut session, &mut events, "One")
                .await;
        let lengths = lengths_after(
            &mut session,
            &mut events,
            &stream,
            &[
                (DMAP_CONTENT_TYPE, dmap_track("One")),
                (DMAP_CONTENT_TYPE, dmap_track("One")),
            ],
        )
        .await;
        assert!(lengths.contains(&Duration::from_secs(200)), "{lengths:?}");
    }

    #[tokio::test]
    async fn a_statement_with_no_title_keeps_the_extent() {
        let (mut session, mut events, _pcm) = session_capturing();
        let stream =
            playing_a_track_of_200_seconds(&mut session, &mut events, "One")
                .await;
        let lengths = lengths_after(
            &mut session,
            &mut events,
            &stream,
            &[(DMAP_CONTENT_TYPE, dmap_untitled())],
        )
        .await;
        assert!(lengths.contains(&Duration::from_secs(200)), "{lengths:?}");
    }

    #[tokio::test]
    async fn a_title_after_the_last_streams_does_not_take_the_next_ones_extent()
    {
        let (mut session, mut events, _pcm) = session_capturing();
        let _first =
            playing_a_track_of_200_seconds(&mut session, &mut events, "One")
                .await;
        session.teardown();
        let _ = progress_lengths(&mut events, Duration::from_millis(100)).await;
        // the next track names its extent, then its title, then its stream
        session.set_parameter(Some("text/parameters"), &progress_line(0, 90));
        session.set_parameter(Some(DMAP_CONTENT_TYPE), &dmap_track("Two"));
        play_realtime(&mut session, 100, 8).await;
        let lengths =
            progress_lengths(&mut events, Duration::from_millis(400)).await;
        assert!(lengths.contains(&Duration::from_secs(90)), "{lengths:?}");
    }

    #[tokio::test]
    async fn a_title_after_a_replaced_stream_does_not_take_the_new_ones_extent()
    {
        let (mut session, mut events, _pcm) = session_capturing();
        let _first =
            playing_a_track_of_200_seconds(&mut session, &mut events, "One")
                .await;
        // a new stream while the first still runs, and the next track's
        // extent and title after it
        let second = open_realtime(&mut session).await;
        session.set_parameter(Some("text/parameters"), &progress_line(0, 90));
        session.set_parameter(Some(DMAP_CONTENT_TYPE), &dmap_track("Two"));
        // (the statement's own event is not the question: the audio is)
        let _ = progress_lengths(&mut events, Duration::from_millis(50)).await;
        send_realtime(&second, 200, 4).await;
        let lengths =
            progress_lengths(&mut events, Duration::from_millis(300)).await;
        assert!(lengths.contains(&Duration::from_secs(90)), "{lengths:?}");
    }

    #[tokio::test]
    async fn a_realtime_stream_of_any_other_format_or_frame_size_is_still_refused(
    ) {
        let key = Some(REALTIME_KEY.to_vec());
        for (format, spf) in [
            (Some(0x400000), Some(352)), // AAC-LC
            (Some(0x80000), Some(352)),  // Apple Lossless 24-bit
            (Some(0x40000), Some(480)),  // another frame size
            (Some(0x40000), None),
            (None, Some(352)),
        ] {
            let (mut session, mut events, _pcm) = session_capturing();
            let body = stream_setup(96, format, spf, key.clone());
            let Err(SetupError::Invalid(why)) =
                session.handle_setup(&body).await
            else {
                panic!("refused: {format:?} {spf:?}")
            };
            assert!(why.contains("stream type Some(96) is not supported"));
            assert!(!session.is_streaming());
            assert!(events.try_recv().is_err(), "nothing was announced");
        }
        // a realtime stream with no usable key is refused too
        for shk in [None, Some(vec![1u8; 16])] {
            let (mut session, mut events, _pcm) = session_capturing();
            let body = stream_setup(96, Some(0x40000), Some(352), shk);
            assert!(matches!(
                session.handle_setup(&body).await,
                Err(SetupError::Invalid(_))
            ));
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    fn the_rtptime_is_read_from_an_rtp_info_header_and_from_nothing_else() {
        assert_eq!(parse_rtptime("seq=1234;rtptime=567890"), Some(567_890));
        assert_eq!(parse_rtptime("rtptime=5"), Some(5));
        // the number ends at the first thing that is not a digit
        assert_eq!(parse_rtptime("rtptime=12x"), Some(12));
        assert_eq!(parse_rtptime("rtptime=7;seq=9"), Some(7));
        assert_eq!(parse_rtptime("rtptime=0"), Some(0));
        assert_eq!(
            parse_rtptime("seq=1;rtptime=4294967295;x=2"),
            Some(u32::MAX)
        );
        // out of range, not a number, or not there
        assert_eq!(parse_rtptime("rtptime=4294967296"), None);
        assert_eq!(parse_rtptime("rtptime="), None);
        assert_eq!(parse_rtptime("rtptime=-5"), None);
        assert_eq!(parse_rtptime("seq=1234"), None);
        assert_eq!(parse_rtptime(""), None);
    }

    #[tokio::test]
    async fn phase_detection_uses_streams_presence() {
        // A dict with no streams is phase 1 (event port), with streams is phase 2.
        let (mut s1, _events) = session();
        let empty = encode_plist(&Dictionary::new()).unwrap();
        let r1 = s1.handle_setup(&empty).await.unwrap();
        assert!(Value::from_reader(io::Cursor::new(r1))
            .unwrap()
            .as_dictionary()
            .unwrap()
            .contains_key("eventPort"));
    }

    #[test]
    fn volume_query_returns_current_volume() {
        let (mut session, mut events) = session();
        // A sender's exact query is "volume\r\n".
        assert_eq!(
            session.get_parameter(b"volume\r\n"),
            b"volume: 0.000000\r\n"
        );
        session.set_parameter(Some("text/parameters"), b"volume: -12.5\r\n");
        assert_eq!(
            session.get_parameter(b"volume\r\n"),
            b"volume: -12.500000\r\n"
        );
        // The volume reaches the host as an event, in dB as sent.
        assert_eq!(events.try_recv(), Ok(Event::Volume { db: -12.5 }));
        // Unknown parameters yield an empty body rather than a bad one.
        assert!(session.get_parameter(b"progress\r\n").is_empty());
    }

    /// One DMAP entry: 4-byte tag + big-endian u32 length + payload.
    fn dmap_entry(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut e = tag.to_vec();
        e.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        e.extend_from_slice(payload);
        e
    }

    /// A complete track statement: `mlit` wrapping title/artist/album.
    fn dmap_track(title: &str) -> Vec<u8> {
        let children = [
            dmap_entry(b"minm", title.as_bytes()),
            dmap_entry(b"asar", b"Artist"),
            dmap_entry(b"asal", b"Album"),
        ]
        .concat();
        dmap_entry(b"mlit", &children)
    }

    /// Run a phase-2 SETUP for a buffered stream, starting the session.
    async fn start_stream(session: &mut Session) {
        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(TYPE_BUFFERED.into()));
        stream.insert("shk".into(), Value::Data(vec![7u8; 32]));
        let mut dict = Dictionary::new();
        dict.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let body = encode_plist(&dict).unwrap();
        // The host's gate is released, once a stream ends, by a thread that
        // closes the sink first: a second stream is admitted a moment later.
        for _ in 0..100 {
            if session.handle_setup(&body).await.is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the stream was never admitted");
    }

    #[tokio::test]
    async fn the_senders_remote_is_told_at_the_start_of_each_session_and_when_it_changes(
    ) {
        let (mut session, mut events) = session();
        // headers seen before the session starts are told when it does
        session.note_remote(Some("1E2A4F0C8B97CC33"), Some("1986535575"));
        assert!(events.try_recv().is_err(), "nothing before a session");
        start_stream(&mut session).await;
        assert!(matches!(
            events.try_recv(),
            Ok(Event::SessionStarted { .. })
        ));
        assert_eq!(
            events.try_recv(),
            Ok(Event::Remote {
                dacp_id: "1E2A4F0C8B97CC33".into(),
                active_remote: "1986535575".into(),
            })
        );
        // the same again says nothing; a change is told at once
        session.note_remote(Some("1E2A4F0C8B97CC33"), Some("1986535575"));
        assert!(events.try_recv().is_err());
        session.note_remote(Some("1E2A4F0C8B97CC33"), Some("42"));
        assert_eq!(
            events.try_recv(),
            Ok(Event::Remote {
                dacp_id: "1E2A4F0C8B97CC33".into(),
                active_remote: "42".into(),
            })
        );
        // a second stream on the same connection is told it again
        session.teardown();
        assert_eq!(events.try_recv(), Ok(Event::SessionEnded));
        start_stream(&mut session).await;
        assert!(matches!(
            events.try_recv(),
            Ok(Event::SessionStarted { .. })
        ));
        assert_eq!(
            events.try_recv(),
            Ok(Event::Remote {
                dacp_id: "1E2A4F0C8B97CC33".into(),
                active_remote: "42".into(),
            })
        );
    }

    #[tokio::test]
    async fn a_remote_that_is_not_what_it_should_be_is_not_passed_on() {
        let (mut session, mut events) = session();
        start_stream(&mut session).await;
        assert!(matches!(
            events.try_recv(),
            Ok(Event::SessionStarted { .. })
        ));
        for (id, remote) in [
            // one without the other
            (Some("1E2A4F0C8B97CC33"), None),
            (None, Some("1986535575")),
            (None, None),
            // not hexadecimal, empty, too long, or carrying more than a name
            (Some("zz"), Some("1")),
            (Some(""), Some("1")),
            (Some("1E2A4F0C8B97CC331E2A4F0C8B97CC331"), Some("1")),
            (Some("AB CD"), Some("1")),
            (Some("AB\r\nHost: evil"), Some("1")),
            (Some("AB;rm"), Some("1")),
            (Some("../../x"), Some("1")),
            // not decimal, empty, too long
            (Some("AB"), Some("a1")),
            (Some("AB"), Some("")),
            (Some("AB"), Some("123456789012345678901")),
            (Some("AB"), Some("1\r\nX: y")),
            (Some("AB"), Some("-1")),
        ] {
            session.note_remote(id, remote);
            assert!(events.try_recv().is_err(), "{id:?} {remote:?}");
        }
        // and the longest good ones pass
        session.note_remote(Some(&"F".repeat(32)), Some(&"9".repeat(20)));
        assert!(matches!(events.try_recv(), Ok(Event::Remote { .. })));
    }

    #[tokio::test]
    async fn metadata_and_artwork_reach_the_host_mid_session() {
        let (mut session, mut events) = session();
        start_stream(&mut session).await;
        assert!(matches!(
            events.try_recv(),
            Ok(Event::SessionStarted { .. })
        ));

        session.set_parameter(Some(DMAP_CONTENT_TYPE), &dmap_track("Song"));
        assert_eq!(
            events.try_recv(),
            Ok(Event::Metadata {
                title: Some("Song".into()),
                artist: Some("Artist".into()),
                album: Some("Album".into()),
            })
        );

        session.set_parameter(Some("image/png"), b"\x89PNG");
        assert_eq!(
            events.try_recv(),
            Ok(Event::Artwork {
                content_type: "image/png".into(),
                data: b"\x89PNG".to_vec(),
            })
        );

        // `image/none` with an empty body is the artwork-cleared statement,
        // forwarded rather than suppressed (it can happen mid-track).
        session.set_parameter(Some("image/none"), b"");
        assert_eq!(
            events.try_recv(),
            Ok(Event::Artwork {
                content_type: "image/none".into(),
                data: Vec::new(),
            })
        );
    }

    #[tokio::test]
    async fn early_metadata_is_latched_until_session_start() {
        let (mut session, mut events) = session();
        // Pushed during the handshake, before SETUP phase 2: nothing yet...
        session.set_parameter(Some(DMAP_CONTENT_TYPE), &dmap_track("First"));
        session.set_parameter(Some(DMAP_CONTENT_TYPE), &dmap_track("Second"));
        session.set_parameter(Some("image/jpeg"), b"JPEG");
        assert!(events.try_recv().is_err());

        // ...and the latest of each replays right after SessionStarted.
        start_stream(&mut session).await;
        assert!(matches!(
            events.try_recv(),
            Ok(Event::SessionStarted { .. })
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(Event::Metadata { title: Some(t), .. }) if t == "Second"
        ));
        assert!(matches!(events.try_recv(), Ok(Event::Artwork { .. })));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn malformed_metadata_never_reaches_the_host() {
        let (mut session, mut events) = session();
        start_stream(&mut session).await;
        assert!(matches!(
            events.try_recv(),
            Ok(Event::SessionStarted { .. })
        ));

        session.set_parameter(Some(DMAP_CONTENT_TYPE), b"");
        session.set_parameter(Some(DMAP_CONTENT_TYPE), b"garbage, not dmap");
        // Truncated: an mlit that claims more payload than exists.
        session.set_parameter(Some(DMAP_CONTENT_TYPE), b"mlit\x00\x00\xff\xff");
        assert!(events.try_recv().is_err());

        // The session itself is unharmed — the volume path still works.
        session.set_parameter(Some("text/parameters"), b"volume: -6.0\r\n");
        assert_eq!(events.try_recv(), Ok(Event::Volume { db: -6.0 }));
    }

    #[tokio::test]
    async fn progress_anchors_the_track_and_reports_the_senders_position() {
        let (mut session, mut events) = session();
        start_stream(&mut session).await;
        while events.try_recv().is_ok() {} // drain SessionStarted

        // A minute-long track, the sender five seconds in.
        let start = 1_000u32;
        let end = start + 44_100 * 60;
        let current = start + 44_100 * 5;
        session.set_parameter(
            Some("text/parameters"),
            format!("progress: {start}/{current}/{end}\r\n").as_bytes(),
        );

        assert_eq!(
            events.try_recv(),
            Ok(Event::Progress {
                elapsed: Duration::from_secs(5),
                duration: Duration::from_secs(60),
            })
        );
        // The extent is what the playback thread needs: it turns the audio it
        // plays into a running position without another word from the sender.
        assert_eq!(
            *session.track.lock().unwrap(),
            Some(Track { start, end }),
            "the track extent must reach the playback thread"
        );
    }

    #[tokio::test]
    async fn progress_before_a_stream_anchors_but_reports_nothing() {
        let (mut session, mut events) = session();
        session.set_parameter(
            Some("text/parameters"),
            b"progress: 0/44100/441000\r\n",
        );
        assert!(
            events.try_recv().is_err(),
            "a position without a stream means nothing"
        );
        assert!(session.track.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn malformed_progress_is_ignored() {
        let (mut session, mut events) = session();
        start_stream(&mut session).await;
        while events.try_recv().is_ok() {}
        for body in [
            &b"progress: 1000/2000\r\n"[..], // too few fields
            b"progress: 1000/2000/3000/4000\r\n", // too many
            b"progress: a/b/c\r\n",          // not numbers
            b"progress:\r\n",                // empty
        ] {
            session.set_parameter(Some("text/parameters"), body);
            assert!(
                events.try_recv().is_err(),
                "unparseable progress must not report: {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[tokio::test]
    async fn progress_after_a_seek_clamps_instead_of_reporting_27_hours() {
        let (mut session, mut events) = session();
        start_stream(&mut session).await;
        while events.try_recv().is_ok() {}
        // `current` before `start`: the subtraction would wrap.
        session.set_parameter(
            Some("text/parameters"),
            b"progress: 44100/0/441000\r\n",
        );
        assert_eq!(
            events.try_recv(),
            Ok(Event::Progress {
                elapsed: Duration::ZERO,
                duration: Duration::from_secs(9),
            })
        );
    }

    #[tokio::test]
    async fn a_new_stream_drops_the_previous_tracks_extent() {
        let (mut session, mut events) = session();
        start_stream(&mut session).await;
        session.set_parameter(
            Some("text/parameters"),
            b"progress: 0/0/441000\r\n",
        );
        assert!(session.track.lock().unwrap().is_some());

        // A second stream on the same connection is a fresh timeline; a stale
        // extent would place the new audio inside the old track.
        start_stream(&mut session).await;
        assert_eq!(*session.track.lock().unwrap(), None);
        while events.try_recv().is_ok() {}
    }

    #[tokio::test]
    async fn volume_and_progress_travel_in_one_body() {
        let (mut session, mut events) = session();
        start_stream(&mut session).await;
        while events.try_recv().is_ok() {}
        session.set_parameter(
            Some("text/parameters"),
            b"volume: -6.0\r\nprogress: 0/44100/441000\r\n",
        );
        assert_eq!(events.try_recv(), Ok(Event::Volume { db: -6.0 }));
        assert_eq!(
            events.try_recv(),
            Ok(Event::Progress {
                elapsed: Duration::from_secs(1),
                duration: Duration::from_secs(10),
            })
        );
    }

    #[test]
    fn parses_real_setrateanchortime() {
        // The exact fields a real Mac sent (milestone-5 capture).
        let mut dict = Dictionary::new();
        dict.insert("rate".into(), Value::Integer(1u64.into()));
        dict.insert(
            "networkTimeTimelineID".into(),
            Value::Integer((-2116301217048756216i64).into()),
        );
        dict.insert(
            "networkTimeSecs".into(),
            Value::Integer(1323152u64.into()),
        );
        dict.insert(
            "networkTimeFrac".into(),
            Value::Integer(6275326383463858176u64.into()),
        );
        dict.insert("networkTimeFlags".into(), Value::Integer(0u64.into()));
        dict.insert("rtpTime".into(), Value::Integer(3174381381u64.into()));
        let body = encode_plist(&dict).unwrap();

        assert_eq!(parse_rate_anchor(&body), Some((1, 3174381381)));
    }

    #[test]
    fn flush_boundary_is_not_sticky() {
        let boundary = AtomicU64::new(100);
        // Stale in-flight audio below the boundary is skipped.
        assert!(skip_before_boundary(&boundary, 50));
        assert!(skip_before_boundary(&boundary, 99));
        // Reaching the boundary consumes it...
        assert!(!skip_before_boundary(&boundary, 100));
        assert_eq!(boundary.load(Ordering::Relaxed), 0);
        // ...so a later re-send epoch with lower sequence numbers plays
        // (the 47-seconds-discarded regression).
        assert!(!skip_before_boundary(&boundary, 50));

        // No boundary set: nothing is skipped.
        assert!(!skip_before_boundary(&AtomicU64::new(0), 7));
    }

    #[test]
    fn parses_real_flushbuffered() {
        // The exact fields a real Mac sent on skip (log capture).
        let mut dict = Dictionary::new();
        dict.insert("flushUntilSeq".into(), Value::Integer(5179978u64.into()));
        dict.insert(
            "flushUntilTS".into(),
            Value::Integer(2204469244u64.into()),
        );
        let body = encode_plist(&dict).unwrap();
        assert_eq!(parse_flush_until_seq(&body), Some(5179978));

        // A body without the field yields None (no boundary set).
        let empty = encode_plist(&Dictionary::new()).unwrap();
        assert_eq!(parse_flush_until_seq(&empty), None);
    }

    #[test]
    fn rate_anchor_pause_and_missing_fields() {
        // rate 0 = pause; rtpTime defaults to 0 when absent.
        let mut dict = Dictionary::new();
        dict.insert("rate".into(), Value::Integer(0u64.into()));
        let body = encode_plist(&dict).unwrap();
        assert_eq!(parse_rate_anchor(&body), Some((0, 0)));

        // No rate field at all → None.
        let empty = encode_plist(&Dictionary::new()).unwrap();
        assert_eq!(parse_rate_anchor(&empty), None);
    }

    #[tokio::test]
    async fn a_volume_that_is_not_a_volume_is_not_passed_on() {
        let (mut session, mut events) = session();
        for line in ["volume: NaN", "volume: inf", "volume: -inf", "volume: x"]
        {
            session.set_parameter(Some("text/parameters"), line.as_bytes());
        }
        assert!(events.try_recv().is_err(), "nothing reaches the host");
        assert_eq!(session.volume, 0.0);
    }

    #[tokio::test]
    async fn a_volume_outside_the_range_is_clamped() {
        let (mut session, mut events) = session();
        session.set_parameter(Some("text/parameters"), b"volume: 12\r\n");
        assert_eq!(events.try_recv().unwrap(), Event::Volume { db: 0.0 });
        session.set_parameter(Some("text/parameters"), b"volume: -900\r\n");
        assert_eq!(events.try_recv().unwrap(), Event::Volume { db: -144.0 });
    }
}
