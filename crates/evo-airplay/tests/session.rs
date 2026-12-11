// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! Whole-session behaviour against the in-process server, driven by the
//! synthetic sender: a stream is decoded, a second sender is refused, a sink
//! that cannot be created refuses the stream, a stream the receiver cannot
//! play is refused, the host can end a session, and a stuck sink never stalls
//! the runtime nor releases the gate before it is closed.
//!
//! The fixture `tests/data/tone_lr.frames` is three seconds of 440 Hz (left)
//! and 880 Hz (right) as raw AAC-LC frames, each prefixed by its big-endian
//! `u32` length. It was made with
//! `ffmpeg -f lavfi -i sine=frequency=440:duration=3 -f lavfi -i
//! sine=frequency=880:duration=3 -filter_complex amerge=inputs=2 -c:a aac
//! -profile:a aac_low -ar 44100 -f adts`, with each ADTS header removed.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use evo_airplay::sender::{channel_hz, parse_frames, Sender, StreamPorts};
use evo_airplay::server::{serve, Context};
use evo_airplay::{
    Admission, AudioSink, Config, Event, Identity, PairingLimiter,
    SessionControl, SessionGate, SingleSession, SinkError, SinkFactory,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedReceiver;

const FRAMES: &[u8] = include_bytes!("data/tone_lr.frames");
const KEY: [u8; 32] = [7u8; 32];
const THREE_SECONDS: usize = 44_100 * 2 * 3;

/// A gate that counts and can be told to drop every peer.
struct CountingGate {
    inner: SingleSession,
    admits: AtomicUsize,
    releases: AtomicUsize,
    drop_peers: bool,
}

impl CountingGate {
    fn new(drop_peers: bool) -> Arc<CountingGate> {
        Arc::new(CountingGate {
            inner: SingleSession::new(),
            admits: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            drop_peers,
        })
    }
    fn admits(&self) -> usize {
        self.admits.load(Ordering::SeqCst)
    }
    fn releases(&self) -> usize {
        self.releases.load(Ordering::SeqCst)
    }
}

impl SessionGate for CountingGate {
    fn accept_peer(&self, _peer: IpAddr) -> bool {
        !self.drop_peers
    }
    fn admit(&self, peer: IpAddr) -> Admission {
        let answer = self.inner.admit(peer);
        if answer == Admission::Allow {
            self.admits.fetch_add(1, Ordering::SeqCst);
        }
        answer
    }
    fn released(&self, peer: IpAddr) {
        self.inner.released(peer);
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
}

/// A sink that keeps what it is given.
struct CaptureSink(Arc<Mutex<Vec<i16>>>);

impl AudioSink for CaptureSink {
    fn write(&mut self, pcm: &[i16]) {
        self.0.lock().expect("pcm lock").extend_from_slice(pcm);
    }
    fn flush(&mut self) {}
}

/// A sink whose write blocks until its stop signal is raised.
struct BlockedSink {
    stop: Arc<AtomicBool>,
    entered: Arc<AtomicBool>,
}

impl AudioSink for BlockedSink {
    fn write(&mut self, _pcm: &[i16]) {
        self.entered.store(true, Ordering::SeqCst);
        while !self.stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn flush(&mut self) {}
    fn stop_signal(&self) -> Option<Arc<AtomicBool>> {
        Some(self.stop.clone())
    }
}

/// A sink whose write blocks until the test lets it go, ignoring any stop
/// signal: the worst case for the session's end.
struct StubbornSink {
    entered: Arc<AtomicBool>,
    go: Arc<(Mutex<bool>, Condvar)>,
}

impl AudioSink for StubbornSink {
    fn write(&mut self, _pcm: &[i16]) {
        self.entered.store(true, Ordering::SeqCst);
        let (lock, cv) = &*self.go;
        let mut open = lock.lock().expect("go lock");
        while !*open {
            open = cv.wait(open).expect("go wait");
        }
    }
    fn flush(&mut self) {}
}

struct Harness {
    addr: SocketAddr,
    events: UnboundedReceiver<Event>,
    control: SessionControl,
    gate: Arc<CountingGate>,
}

async fn start(factory: SinkFactory, gate: Arc<CountingGate>) -> Harness {
    start_custom(factory, gate, None, PairingLimiter::default()).await
}

async fn start_custom(
    factory: SinkFactory,
    gate: Arc<CountingGate>,
    password: Option<&str>,
    limiter: PairingLimiter,
) -> Harness {
    start_bound("127.0.0.1:0", factory, gate, password, limiter).await
}

async fn start_bound(
    bind: &str,
    factory: SinkFactory,
    gate: Arc<CountingGate>,
    password: Option<&str>,
    limiter: PairingLimiter,
) -> Harness {
    let listener = TcpListener::bind(bind).await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (events_tx, events) = tokio::sync::mpsc::unbounded_channel();
    let control = SessionControl::new();
    let context = Arc::new(Context {
        config: Config {
            name: "Test Room".into(),
            port: addr.port(),
            mac: [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff],
            model: "EvoAudio,1".into(),
            source_version: "366.0".into(),
            features: 0x0001_8340_405F_CA00,
            status_flags: 0x4,
            password: password.map(str::to_string),
        },
        identity: Identity::generate(),
        sink_factory: factory,
        events: events_tx,
        gate: gate.clone(),
        control: control.clone(),
        limiter,
    });
    tokio::spawn(serve(listener, context));
    Harness {
        addr,
        events,
        control,
        gate,
    }
}

fn capture() -> (SinkFactory, Arc<Mutex<Vec<i16>>>) {
    let pcm = Arc::new(Mutex::new(Vec::new()));
    let sink = pcm.clone();
    let factory: SinkFactory =
        Arc::new(move |_, _| Ok(Box::new(CaptureSink(sink.clone()))));
    (factory, pcm)
}

/// Pair, run the handshakes and set the stream up, returning the sender and
/// the answer to the stream's SETUP.
async fn begin(
    addr: SocketAddr,
    stream_type: u64,
) -> (Sender, evo_airplay::sender::Reply, Option<StreamPorts>) {
    let mut sender = Sender::connect(addr, "3939").await.expect("pair");
    sender.fp_setup().await.expect("fp-setup");
    assert!(sender.setup_event().await.expect("setup 1").is_ok());
    let (reply, ports) = sender
        .setup_stream(stream_type, &KEY)
        .await
        .expect("setup 2");
    (sender, reply, ports)
}

async fn send_all(sender: &Sender, ports: StreamPorts) {
    let mut data = sender.open_data(ports, &KEY).await.expect("data");
    for frame in parse_frames(FRAMES) {
        data.send_frame(frame).await.expect("send");
    }
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..400 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn wait_event(
    rx: &mut UnboundedReceiver<Event>,
    want: impl Fn(&Event) -> bool,
) -> Event {
    let wait = async {
        loop {
            match rx.recv().await {
                Some(event) if want(&event) => return event,
                Some(_) => {}
                None => panic!("event channel closed"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("timed out waiting for an event")
}

#[tokio::test]
async fn a_stream_is_decoded_and_its_events_arrive() {
    let (factory, pcm) = capture();
    let mut h = start(factory, CountingGate::new(false)).await;
    let (mut sender, reply, ports) = begin(h.addr, 103).await;
    assert!(reply.is_ok(), "SETUP: {}", reply.status);
    let ports = ports.expect("ports");
    assert!(sender.record().await.expect("record").is_ok());
    sender.set_volume(-12.5).await.expect("volume");
    sender
        .set_metadata("Title", "Artist", "Album")
        .await
        .expect("meta");
    send_all(&sender, ports).await;
    sender.set_rate(1, 1_000_000).await.expect("rate");

    eventually("three seconds of audio", || {
        pcm.lock().expect("pcm").len() >= THREE_SECONDS - 4_096
    })
    .await;
    let heard = pcm.lock().expect("pcm").clone();
    let left = channel_hz(&heard, 0, 44_100);
    let right = channel_hz(&heard, 1, 44_100);
    assert!(
        (left - 440.0).abs() < 440.0 * 0.02,
        "left channel {left} Hz"
    );
    assert!(
        (right - 880.0).abs() < 880.0 * 0.02,
        "right channel {right} Hz"
    );

    wait_event(&mut h.events, |e| matches!(e, Event::SessionStarted { .. }))
        .await;
    wait_event(
        &mut h.events,
        |e| matches!(e, Event::Volume { db } if (*db + 12.5).abs() < 0.01),
    )
    .await;
    wait_event(
        &mut h.events,
        |e| matches!(e, Event::Metadata { title: Some(t), .. } if t == "Title"),
    )
    .await;

    assert!(sender.teardown().await.expect("teardown").is_ok());
    wait_event(&mut h.events, |e| matches!(e, Event::SessionEnded)).await;
    drop(sender);
    eventually("the gate is released", || h.gate.releases() == 1).await;
    assert_eq!(h.gate.admits(), 1);
}

#[tokio::test]
async fn a_pause_holds_the_audio_and_resume_plays_all_of_it() {
    let (factory, pcm) = capture();
    let h = start(factory, CountingGate::new(false)).await;
    let (mut sender, _, ports) = begin(h.addr, 103).await;
    let ports = ports.expect("ports");
    sender.record().await.expect("record");
    sender.set_rate(0, 1_000_000).await.expect("pause");
    send_all(&sender, ports).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        pcm.lock().expect("pcm").len(),
        0,
        "audio was played while paused"
    );
    sender.set_rate(1, 1_000_000).await.expect("resume");
    eventually("all of the held audio", || {
        pcm.lock().expect("pcm").len() >= THREE_SECONDS - 4_096
    })
    .await;
}

#[tokio::test]
async fn a_second_sender_is_refused_while_one_streams_and_admitted_after() {
    let (factory, _pcm) = capture();
    let h = start(factory, CountingGate::new(false)).await;
    let (mut first, reply, _) = begin(h.addr, 103).await;
    assert!(reply.is_ok());

    let (_second, refused, ports) = begin(h.addr, 103).await;
    assert_eq!(refused.code(), 453, "{}", refused.status);
    assert!(ports.is_none());
    assert_eq!(h.gate.admits(), 1, "the refusal took no slot");

    first.teardown().await.expect("teardown");
    drop(first);
    eventually("the first session's slot is free", || {
        h.gate.releases() == 1
    })
    .await;
    let (_third, reply, _) = begin(h.addr, 103).await;
    assert!(
        reply.is_ok(),
        "a sender is admitted once the first has ended"
    );
}

#[tokio::test]
async fn a_sink_that_cannot_be_created_refuses_the_stream() {
    let factory: SinkFactory =
        Arc::new(|_, _| Err(SinkError::new("the device is busy")));
    let mut h = start(factory, CountingGate::new(false)).await;
    let (_sender, reply, ports) = begin(h.addr, 103).await;
    assert_eq!(reply.code(), 503, "{}", reply.status);
    assert!(ports.is_none());
    eventually("the admitted slot is returned", || {
        h.gate.admits() == 1 && h.gate.releases() == 1
    })
    .await;
    while let Ok(event) = h.events.try_recv() {
        assert!(
            !matches!(event, Event::SessionStarted { .. }),
            "a refused stream must never be announced"
        );
    }
}

#[tokio::test]
async fn a_stream_type_the_receiver_cannot_play_is_refused_not_silenced() {
    let (factory, _pcm) = capture();
    let h = start(factory, CountingGate::new(false)).await;
    let (_sender, reply, ports) = begin(h.addr, 96).await;
    assert_eq!(reply.code(), 400, "{}", reply.status);
    assert!(ports.is_none());
    assert_eq!(
        h.gate.admits(),
        0,
        "the gate is not consulted for a stream that cannot play"
    );
}

/// A sender that tears its stream down but keeps the connection open frees
/// the device and the gate at once: the next stream, from this sender or
/// another, must not find them held until the connection is dropped.
#[tokio::test]
async fn a_teardown_closes_the_stream_while_the_connection_stays_open() {
    let closed = Arc::new(AtomicUsize::new(0));
    let closes = closed.clone();
    struct Closing(Arc<AtomicUsize>);
    impl AudioSink for Closing {
        fn write(&mut self, _pcm: &[i16]) {}
        fn flush(&mut self) {}
    }
    impl Drop for Closing {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let factory: SinkFactory =
        Arc::new(move |_, _| Ok(Box::new(Closing(closes.clone()))));
    let gate = CountingGate::new(false);
    let h = start(factory, gate.clone()).await;

    let (mut sender, reply, ports) = begin(h.addr, 103).await;
    assert!(reply.is_ok());
    assert!(ports.is_some());
    assert_eq!(gate.admits(), 1);

    assert!(sender.teardown().await.expect("teardown").is_ok());
    eventually("the sink is closed", || closed.load(Ordering::SeqCst) == 1)
        .await;
    eventually("the gate is released", || gate.releases() == 1).await;
    assert!(
        !sender.is_closed().await,
        "the sender's connection is not the receiver's to close"
    );
    // The connection streams again.
    let (again, _) = sender.setup_stream(103, &KEY).await.expect("setup");
    assert!(again.is_ok(), "{}", again.status);
    assert_eq!(gate.admits(), 2);
}

#[tokio::test]
async fn the_host_can_end_the_running_session() {
    let (factory, _pcm) = capture();
    let mut h = start(factory, CountingGate::new(false)).await;
    let (mut sender, reply, _) = begin(h.addr, 103).await;
    assert!(reply.is_ok());
    assert!(sender.record().await.expect("record").is_ok());
    wait_event(&mut h.events, |e| matches!(e, Event::SessionStarted { .. }))
        .await;

    assert!(h.control.end_session(), "a session was running");
    wait_event(&mut h.events, |e| matches!(e, Event::SessionEnded)).await;
    let mut closed = false;
    for _ in 0..200 {
        if sender.is_closed().await {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(closed, "the control connection was not closed");
    eventually("the gate is released", || h.gate.releases() == 1).await;
    assert!(!h.control.end_session(), "nothing left to end");
}

#[tokio::test]
async fn a_peer_the_gate_rejects_gets_no_reply() {
    let (factory, _pcm) = capture();
    let h = start(factory, CountingGate::new(true)).await;
    let outcome = Sender::connect(h.addr, "3939").await;
    assert!(
        outcome.is_err(),
        "a rejected peer must not complete pairing"
    );
    assert_eq!(h.gate.admits(), 0);
}

#[tokio::test]
async fn a_sink_blocked_in_write_is_released_by_its_stop_signal() {
    let entered = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (e, s) = (entered.clone(), stop.clone());
    let factory: SinkFactory = Arc::new(move |_, _| {
        Ok(Box::new(BlockedSink {
            stop: s.clone(),
            entered: e.clone(),
        }))
    });
    let h = start(factory, CountingGate::new(false)).await;
    let (sender, _, ports) = begin(h.addr, 103).await;
    send_all(&sender, ports.expect("ports")).await;
    eventually("the sink is blocked in write", || {
        entered.load(Ordering::SeqCst)
    })
    .await;

    assert!(h.control.end_session());
    eventually("the blocked sink is stopped and the gate released", || {
        h.gate.releases() == 1
    })
    .await;
    assert!(stop.load(Ordering::SeqCst), "the stop signal was raised");
}

#[tokio::test]
async fn a_sink_that_ignores_stop_cannot_stall_the_runtime_or_free_the_gate_early(
) {
    let entered = Arc::new(AtomicBool::new(false));
    let go = Arc::new((Mutex::new(false), Condvar::new()));
    let (e, g) = (entered.clone(), go.clone());
    let factory: SinkFactory = Arc::new(move |_, _| {
        Ok(Box::new(StubbornSink {
            entered: e.clone(),
            go: g.clone(),
        }))
    });
    let h = start(factory, CountingGate::new(false)).await;
    let (sender, _, ports) = begin(h.addr, 103).await;
    send_all(&sender, ports.expect("ports")).await;
    eventually("the sink is stuck in write", || {
        entered.load(Ordering::SeqCst)
    })
    .await;

    assert!(h.control.end_session());
    // This test runs on a single-threaded runtime. If ending the session
    // joined the stuck playback thread on it, nothing below would ever run.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.gate.releases(),
        0,
        "the gate must not be released while the sink is still open"
    );

    let (lock, cv) = &*go;
    *lock.lock().expect("go lock") = true;
    cv.notify_all();
    eventually("the gate is released once the sink returns", || {
        h.gate.releases() == 1
    })
    .await;
}

#[tokio::test]
async fn a_peer_that_keeps_guessing_is_told_to_back_off_then_may_try_again() {
    let (factory, _pcm) = capture();
    let h = start_custom(
        factory,
        CountingGate::new(false),
        Some("sekrit1"),
        PairingLimiter::new(3, Duration::from_millis(600)),
    )
    .await;
    for _ in 0..3 {
        let refused = Sender::connect(h.addr, "wrong").await.err();
        let refused = refused.expect("a wrong password is refused");
        assert!(
            refused.to_string().contains("Some(2)"),
            "authentication error: {refused}"
        );
    }
    // The right password is now turned away: this peer must wait.
    let backed_off = Sender::connect(h.addr, "sekrit1")
        .await
        .err()
        .expect("locked out");
    assert!(
        backed_off.to_string().contains("Some(3)"),
        "backoff error: {backed_off}"
    );
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        Sender::connect(h.addr, "sekrit1").await.is_ok(),
        "the right password pairs once the wait is over"
    );
}

#[tokio::test]
async fn a_success_resets_the_failure_count() {
    let (factory, _pcm) = capture();
    let h = start_custom(
        factory,
        CountingGate::new(false),
        Some("sekrit1"),
        PairingLimiter::new(3, Duration::from_secs(30)),
    )
    .await;
    for _ in 0..2 {
        assert!(Sender::connect(h.addr, "wrong").await.is_err());
    }
    assert!(Sender::connect(h.addr, "sekrit1").await.is_ok());
    for _ in 0..2 {
        assert!(Sender::connect(h.addr, "wrong").await.is_err());
    }
    assert!(
        Sender::connect(h.addr, "sekrit1").await.is_ok(),
        "two failures after a success are not a lockout"
    );
}

#[tokio::test]
async fn hostile_connections_do_not_disturb_a_running_session() {
    use rand::{RngCore, SeedableRng};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let (factory, pcm) = capture();
    let mut h = start(factory, CountingGate::new(false)).await;
    let (mut sender, reply, ports) = begin(h.addr, 103).await;
    assert!(reply.is_ok());
    let ports = ports.expect("ports");
    sender.record().await.expect("record");

    let mut rng = rand::rngs::StdRng::seed_from_u64(11);
    let mut noise = vec![0u8; 4096];
    rng.fill_bytes(&mut noise);
    let mut long_head = b"GET /info HTTP/1.1\r\n".to_vec();
    for _ in 0..4000 {
        long_head.extend_from_slice(b"X-Pad: padpadpadpad\r\n");
    }
    let attacks: Vec<Vec<u8>> = vec![
        noise,
        long_head,
        b"POST /pair-setup RTSP/1.0\r\nContent-Length: 99999999\r\n\r\n".to_vec(),
        b"POST /pair-setup RTSP/1.0\r\nContent-Length: 4\r\n\r\n\xff\xff\xff\xff"
            .to_vec(),
        b"POST /pair-setup RTSP/1.0\r\nContent-Length: -1\r\n\r\n".to_vec(),
        b"\x00\x01\x02".to_vec(),
        b"SETUP rtsp://x/1 RTSP/1.0\r\nContent-Length: 0\r\n\r\n".to_vec(),
        b"\r\n\r\n\r\n\r\n".to_vec(),
    ];
    for attack in attacks {
        let mut hostile = TcpStream::connect(h.addr).await.expect("connect");
        let _ = hostile.write_all(&attack).await;
        let _ = hostile.shutdown().await;
        let mut sink = Vec::new();
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            hostile.read_to_end(&mut sink),
        )
        .await
        .expect("the receiver must close or answer, not hang");
    }

    // The session that was playing all along still works.
    assert!(sender.info().await.expect("info").is_ok());
    send_all(&sender, ports).await;
    sender.set_rate(1, 1_000_000).await.expect("rate");
    eventually("the stream still plays", || {
        pcm.lock().expect("pcm").len() >= THREE_SECONDS - 4_096
    })
    .await;
    wait_event(&mut h.events, |e| matches!(e, Event::SessionStarted { .. }))
        .await;
}

#[tokio::test]
async fn a_setup_that_is_not_a_binary_plist_or_nests_absurdly_is_refused_and_the_receiver_lives(
) {
    let (factory, _pcm) = capture();
    let h = start(factory, CountingGate::new(false)).await;
    let mut sender = Sender::connect(h.addr, "3939").await.expect("pair");
    sender.fp_setup().await.expect("fp-setup");
    let headers = "Content-Type: application/x-apple-binary-plist\r\n";

    let xml = b"<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>streams</key>\
        <array/></dict></plist>";
    let reply = sender
        .request("SETUP rtsp://x/1 RTSP/1.0", headers, xml)
        .await
        .expect("answered");
    assert_eq!(reply.code(), 400, "{}", reply.status);

    // 200,000 nested arrays: a stack overflow would abort this whole test run.
    let depth = 200_000usize;
    let mut deep = b"bplist00".to_vec();
    for i in 0..depth {
        deep.push(0xA1);
        deep.extend_from_slice(&((i as u32) + 1).to_be_bytes());
    }
    deep.extend_from_slice(&[0x10, 0x01]);
    let table_at = deep.len();
    for i in 0..=depth {
        deep.extend_from_slice(&((8 + 5 * i) as u32).to_be_bytes());
    }
    deep.extend_from_slice(&[0; 6]);
    deep.extend_from_slice(&[4, 4]);
    deep.extend_from_slice(&((depth + 1) as u64).to_be_bytes());
    deep.extend_from_slice(&0u64.to_be_bytes());
    deep.extend_from_slice(&(table_at as u64).to_be_bytes());
    let reply = sender
        .request("SETUP rtsp://x/1 RTSP/1.0", headers, &deep)
        .await
        .expect("answered");
    assert_eq!(reply.code(), 400, "{}", reply.status);

    assert!(sender.info().await.expect("still serving").is_ok());
}

#[tokio::test]
async fn cancelling_the_receiver_closes_the_listener_and_every_connection() {
    let (factory, _pcm) = capture();
    let gate = CountingGate::new(false);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (events_tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let context = Arc::new(Context::new(
        Config {
            name: "Test Room".into(),
            port: addr.port(),
            mac: [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff],
            model: "EvoAudio,1".into(),
            source_version: "366.0".into(),
            features: 0x0001_8340_405F_CA00,
            status_flags: 0x4,
            password: None,
        },
        Identity::generate(),
        factory,
        events_tx,
    ));
    let mut context = Arc::try_unwrap(context).ok().expect("sole owner");
    context.gate = gate.clone();
    let server = tokio::spawn(serve(listener, Arc::new(context)));

    // One streaming session, and one connection that never gets past hello.
    let (_streaming, reply, _) = begin(addr, 103).await;
    assert!(reply.is_ok());
    let mut idle = tokio::net::TcpStream::connect(addr).await.expect("idle");

    server.abort();
    let _ = server.await;

    use tokio::io::AsyncReadExt;
    let mut byte = [0u8; 1];
    let closed =
        tokio::time::timeout(Duration::from_secs(3), idle.read(&mut byte))
            .await
            .expect("the idle connection must be closed, not left open");
    assert!(matches!(closed, Ok(0) | Err(_)));
    assert!(
        tokio::net::TcpStream::connect(addr).await.is_err(),
        "the listener is closed"
    );
    eventually("the streaming session released its slot", || {
        gate.releases() == 1
    })
    .await;
}

/// The IPv6 link-local addresses of this host with the index of the interface
/// each is on, as the kernel lists them (Linux only; empty elsewhere).
fn link_local_addresses() -> Vec<(Ipv6Addr, u32)> {
    let Ok(text) = std::fs::read_to_string("/proc/net/if_inet6") else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let (addr, index, _prefix, scope) =
                (f.next()?, f.next()?, f.next()?, f.next()?);
            if u32::from_str_radix(scope, 16).ok()? != 0x20 {
                return None;
            }
            let bits = u128::from_str_radix(addr, 16).ok()?;
            Some((Ipv6Addr::from(bits), u32::from_str_radix(index, 16).ok()?))
        })
        .collect()
}

/// An address of this host that a sender on the local link would use, with
/// the receiver's port, if the host has one that can be connected to.
async fn link_local_target(port: u16) -> Option<SocketAddrV6> {
    for (ip, scope) in link_local_addresses() {
        let addr = SocketAddrV6::new(ip, port, 0, scope);
        if tokio::net::TcpStream::connect(SocketAddr::V6(addr))
            .await
            .is_ok()
        {
            return Some(addr);
        }
    }
    None
}

#[tokio::test]
async fn a_sender_on_the_ipv6_link_local_address_gets_its_stream_set_up() {
    // An Apple sender on a home network reaches the receiver by the
    // receiver's link-local IPv6 address. Every channel the receiver opens
    // for the session must be bound on that address *and its interface*: a
    // link-local bind with no interface is refused by the kernel (EINVAL)
    // and the sender is told 503.
    let (factory, pcm) = capture();
    let mut h = start_bound(
        "[::]:0",
        factory,
        CountingGate::new(false),
        None,
        PairingLimiter::default(),
    )
    .await;
    let Some(target) = link_local_target(h.addr.port()).await else {
        eprintln!(
            "SKIPPED: this host has no connectable IPv6 link-local address"
        );
        return;
    };
    let mut sender = Sender::connect(SocketAddr::V6(target), "3939")
        .await
        .expect("pair");
    sender.fp_setup().await.expect("fp-setup");
    let timing = sender.setup_event().await.expect("setup 1");
    assert!(timing.is_ok(), "SETUP 1 over {target}: {}", timing.code());
    // The address the sender is told its peer is on is the address it
    // reached the receiver by, as that address is written: the interface
    // is in the connection, not in the name.
    let said = target.ip().to_string();
    assert!(
        timing
            .body
            .windows(said.len())
            .any(|w| w == said.as_bytes()),
        "the answer names {said}"
    );
    assert!(!timing.body.contains(&b'%'), "no interface in the address");
    let (reply, ports) = sender.setup_stream(103, &KEY).await.expect("setup 2");
    assert!(reply.is_ok(), "SETUP 2 over {target}: {}", reply.code());
    let ports = ports.expect("the stream's ports were announced");
    // the audio flows on the channels the receiver opened on that link
    send_all(&sender, ports).await;
    eventually("the audio is played", || {
        pcm.lock().expect("pcm lock").len() >= THREE_SECONDS
    })
    .await;
    // and the host is told which link the sender is on
    let started = wait_event(&mut h.events, |e| {
        matches!(e, Event::SessionStarted { .. })
    })
    .await;
    let Event::SessionStarted {
        peer, peer_scope, ..
    } = started
    else {
        unreachable!()
    };
    assert_eq!(peer, IpAddr::V6(*target.ip()));
    assert_eq!(peer_scope, target.scope_id());
}

/// Pair, run the handshakes and set a realtime stream up.
async fn begin_realtime(
    addr: SocketAddr,
) -> (Sender, evo_airplay::sender::Reply, Option<StreamPorts>) {
    let mut sender = Sender::connect(addr, "3939").await.expect("pair");
    sender.fp_setup().await.expect("fp-setup");
    assert!(sender.setup_event().await.expect("setup 1").is_ok());
    let (reply, ports) = sender.setup_realtime(&KEY).await.expect("setup 2");
    (sender, reply, ports)
}

#[tokio::test]
async fn a_realtime_stream_is_played_bit_for_bit_and_ends_with_the_connection_open(
) {
    use sha2::{Digest, Sha256};
    // 375 Apple Lossless packets of 352 frames (see
    // tests/data/make_alac_frames.py): sealed by the sender, sent as UDP
    // datagrams, opened, decoded and played. The codec is lossless, so what
    // reaches the sink is exactly the PCM they were made from.
    let frames = include_bytes!("data/tone_lr_alac.frames");
    let source = include_str!("data/tone_lr_alac.pcm.sha256");
    let (factory, pcm) = capture();
    let gate = CountingGate::new(false);
    let mut h = start(factory, gate.clone()).await;
    let (mut sender, reply, ports) = begin_realtime(h.addr).await;
    assert!(reply.is_ok(), "SETUP: {}", reply.status);
    let ports = ports.expect("ports");
    assert_eq!(gate.admits(), 1);
    assert!(sender.record().await.expect("record").is_ok());

    let mut channel = sender.open_realtime(ports, &KEY).await.expect("open");
    for frame in parse_frames(frames) {
        channel.send_frame(frame).await.expect("send");
        // the sender plays in real time; a millisecond keeps a loopback
        // socket from being overrun
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let want = 375 * 352 * 2;
    eventually("all of the audio", || {
        pcm.lock().expect("pcm").len() >= want
    })
    .await;
    let heard = pcm.lock().expect("pcm").clone();
    assert_eq!(heard.len(), want);
    let mut hash = Sha256::new();
    for sample in &heard {
        hash.update(sample.to_le_bytes());
    }
    let mut got = String::new();
    for byte in hash.finalize() {
        use std::fmt::Write;
        write!(got, "{byte:02x}").unwrap();
    }
    assert_eq!(got, source.trim(), "the PCM the stream was made from");
    let left = channel_hz(&heard, 0, 44_100);
    let right = channel_hz(&heard, 1, 44_100);
    assert!((left - 440.0).abs() < 440.0 * 0.02, "left {left} Hz");
    assert!((right - 880.0).abs() < 880.0 * 0.02, "right {right} Hz");
    wait_event(&mut h.events, |e| {
        matches!(
            e,
            Event::SessionStarted {
                rate: 44_100,
                channels: 2,
                ..
            }
        )
    })
    .await;

    // the sender says goodbye: the sink is closed and the gate released, and
    // its connection is still its own
    assert!(sender.teardown().await.expect("teardown").is_ok());
    eventually("the gate is released", || gate.releases() == 1).await;
    assert!(!sender.is_closed().await);
}

#[tokio::test]
async fn a_realtime_stream_of_another_format_is_refused_with_a_400() {
    let (factory, _pcm) = capture();
    let gate = CountingGate::new(false);
    let h = start(factory, gate.clone()).await;
    // The plain stream setup says AAC-LC with 1024 frames to a packet: as a
    // realtime stream that is not the one format played.
    let mut sender = Sender::connect(h.addr, "3939").await.expect("pair");
    sender.fp_setup().await.expect("fp-setup");
    assert!(sender.setup_event().await.expect("setup 1").is_ok());
    let (reply, ports) = sender.setup_stream(96, &KEY).await.expect("setup 2");
    assert_eq!(reply.code(), 400, "{}", reply.status);
    assert!(ports.is_none());
    assert_eq!(gate.admits(), 0, "nothing was admitted");
}

/// A sink that takes nothing until it is let go, then keeps everything it is
/// given: audio queues up behind it, as it does behind a slow device.
struct GatedSink {
    open: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    pcm: Arc<Mutex<Vec<i16>>>,
}

impl AudioSink for GatedSink {
    fn write(&mut self, pcm: &[i16]) {
        while !self.open.load(Ordering::Acquire) {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.pcm.lock().expect("pcm lock").extend_from_slice(pcm);
    }
    fn flush(&mut self) {}
    fn stop_signal(&self) -> Option<Arc<AtomicBool>> {
        Some(self.stop.clone())
    }
}

/// A factory whose sinks are gated by the returned switch.
fn gated() -> (SinkFactory, Arc<AtomicBool>, Arc<Mutex<Vec<i16>>>) {
    let open = Arc::new(AtomicBool::new(false));
    let pcm = Arc::new(Mutex::new(Vec::new()));
    let (o, p) = (open.clone(), pcm.clone());
    let factory: SinkFactory = Arc::new(move |_, _| {
        Ok(Box::new(GatedSink {
            open: o.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            pcm: p.clone(),
        }))
    });
    (factory, open, pcm)
}

/// The RTP timestamp the synthetic sender gives packet `seq`.
fn realtime_timestamp(seq: u32) -> u32 {
    1_000_000u32.wrapping_add(seq * 352)
}

/// The PCM fixture packets `from..to` come out as: played through a server of
/// their own, with nothing flushed.
async fn alac_pcm(from: usize, to: usize) -> Vec<i16> {
    let frames = include_bytes!("data/tone_lr_alac.frames");
    let frames = parse_frames(frames);
    let (factory, pcm) = capture();
    let h = start(factory, CountingGate::new(false)).await;
    let (sender, reply, ports) = begin_realtime(h.addr).await;
    assert!(reply.is_ok(), "SETUP: {}", reply.status);
    let mut channel = sender
        .open_realtime(ports.expect("ports"), &KEY)
        .await
        .expect("open");
    for frame in &frames[from..to] {
        channel.send_frame(frame).await.expect("send");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let want = (to - from) * 352 * 2;
    eventually("the reference audio", || {
        pcm.lock().expect("pcm").len() >= want
    })
    .await;
    let heard = pcm.lock().expect("pcm").clone();
    heard
}

#[tokio::test]
async fn a_plain_flush_on_a_realtime_stream_drops_the_queued_audio_and_the_stream_plays_on(
) {
    let frames = include_bytes!("data/tone_lr_alac.frames");
    let frames = parse_frames(frames);
    let (factory, open, pcm) = gated();
    let gate = CountingGate::new(false);
    let h = start(factory, gate.clone()).await;
    let (mut sender, reply, ports) = begin_realtime(h.addr).await;
    assert!(reply.is_ok(), "SETUP: {}", reply.status);
    assert!(sender.record().await.expect("record").is_ok());
    let mut channel = sender
        .open_realtime(ports.expect("ports"), &KEY)
        .await
        .expect("open");

    // forty packets queue up behind the sink, which has taken none
    for frame in &frames[..40] {
        channel.send_frame(frame).await.expect("send");
    }
    tokio::time::sleep(Duration::from_millis(400)).await;

    // the sender says: nothing before the timestamp of its next packet
    let flushed = sender
        .request(
            "FLUSH rtsp://x/1 RTSP/1.0",
            &format!("RTP-Info: seq=40;rtptime={}\r\n", realtime_timestamp(40)),
            b"",
        )
        .await
        .expect("flush");
    assert_eq!(flushed.code(), 200, "{}", flushed.status);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // the stream goes on from there
    for frame in &frames[40..60] {
        channel.send_frame(frame).await.expect("send");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    open.store(true, Ordering::Release);
    let later = alac_pcm(40, 60).await;
    eventually("the packets after the flush are played", || {
        pcm.lock().expect("pcm").len() >= later.len()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let heard = pcm.lock().expect("pcm").clone();
    // everything after the flush, and of what came before it at most the one
    // short piece the sink already held when the flush landed
    assert!(heard.len() >= later.len(), "{}", heard.len());
    assert!(
        heard.len() <= later.len() + 256,
        "the 40 queued packets were dropped: {} samples heard",
        heard.len()
    );
    assert_eq!(
        heard[heard.len() - later.len()..],
        later[..],
        "the packets after the flush play whole, in order"
    );

    // the session is still up
    assert!(!sender.is_closed().await);
    assert_eq!(gate.releases(), 0, "the stream was not ended");
    assert!(sender.teardown().await.expect("teardown").is_ok());
    eventually("the gate is released", || gate.releases() == 1).await;
}

#[tokio::test]
async fn a_plain_flush_with_no_timestamp_drops_everything_queued() {
    // one flush to a session: a sink that is held in a write takes the next
    // request only when it comes out of it, so two flushes would be one
    for extra in ["", "RTP-Info: seq=40;rtptime=0\r\n", "RTP-Info: seq=40\r\n"]
    {
        let frames = include_bytes!("data/tone_lr_alac.frames");
        let frames = parse_frames(frames);
        let (factory, open, pcm) = gated();
        let h = start(factory, CountingGate::new(false)).await;
        let (mut sender, reply, ports) = begin_realtime(h.addr).await;
        assert!(reply.is_ok(), "SETUP: {}", reply.status);
        let mut channel = sender
            .open_realtime(ports.expect("ports"), &KEY)
            .await
            .expect("open");
        for frame in &frames[..40] {
            channel.send_frame(frame).await.expect("send");
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let flushed = sender
            .request("FLUSH rtsp://x/1 RTSP/1.0", extra, b"")
            .await
            .expect("flush");
        assert_eq!(flushed.code(), 200, "{extra:?}: {}", flushed.status);
        tokio::time::sleep(Duration::from_millis(200)).await;
        open.store(true, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(600)).await;
        let heard = pcm.lock().expect("pcm").len();
        assert!(
            heard <= 256,
            "{extra:?}: everything queued was dropped: {heard} samples heard"
        );
        // and what comes next plays
        for frame in &frames[40..44] {
            channel.send_frame(frame).await.expect("send");
        }
        let next = alac_pcm(40, 44).await;
        eventually("the next packets are played", || {
            pcm.lock().expect("pcm").len() >= heard + next.len()
        })
        .await;
        assert!(sender.teardown().await.expect("teardown").is_ok());
    }
}

#[tokio::test]
async fn a_plain_flush_is_still_not_implemented_for_a_buffered_stream_and_for_no_stream(
) {
    let (factory, _pcm) = capture();
    let h = start(factory, CountingGate::new(false)).await;
    let mut sender = Sender::connect(h.addr, "3939").await.expect("pair");
    sender.fp_setup().await.expect("fp-setup");
    assert!(sender.setup_event().await.expect("setup 1").is_ok());
    // no stream yet
    let none = sender
        .request("FLUSH rtsp://x/1 RTSP/1.0", "RTP-Info: rtptime=5\r\n", b"")
        .await
        .expect("flush");
    assert_eq!(none.code(), 501, "{}", none.status);
    // a buffered stream
    let (reply, _) = sender.setup_stream(103, &KEY).await.expect("setup 2");
    assert!(reply.is_ok());
    let buffered = sender
        .request("FLUSH rtsp://x/1 RTSP/1.0", "RTP-Info: rtptime=5\r\n", b"")
        .await
        .expect("flush");
    assert_eq!(buffered.code(), 501, "{}", buffered.status);
    // the connection is still good
    assert!(sender.teardown().await.expect("teardown").is_ok());
}

#[tokio::test]
async fn a_plain_flush_keeps_the_audio_from_its_timestamp_on() {
    // "all packets up to, but not including, this one": forty are queued, the
    // flush names the twentieth's timestamp, so the first nineteen go and the
    // twentieth on stay
    let frames = include_bytes!("data/tone_lr_alac.frames");
    let frames = parse_frames(frames);
    let (factory, open, pcm) = gated();
    let h = start(factory, CountingGate::new(false)).await;
    let (mut sender, reply, ports) = begin_realtime(h.addr).await;
    assert!(reply.is_ok(), "SETUP: {}", reply.status);
    let mut channel = sender
        .open_realtime(ports.expect("ports"), &KEY)
        .await
        .expect("open");
    for frame in &frames[..40] {
        channel.send_frame(frame).await.expect("send");
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let flushed = sender
        .request(
            "FLUSH rtsp://x/1 RTSP/1.0",
            &format!("RTP-Info: seq=20;rtptime={}\r\n", realtime_timestamp(20)),
            b"",
        )
        .await
        .expect("flush");
    assert_eq!(flushed.code(), 200, "{}", flushed.status);
    tokio::time::sleep(Duration::from_millis(200)).await;
    open.store(true, Ordering::Release);
    let kept = alac_pcm(20, 40).await;
    eventually("the audio from the timestamp on is played", || {
        pcm.lock().expect("pcm").len() >= kept.len()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let heard = pcm.lock().expect("pcm").clone();
    assert!(
        heard.len() <= kept.len() + 256,
        "the earlier packets were dropped: {} samples heard",
        heard.len()
    );
    assert_eq!(heard[heard.len() - kept.len()..], kept[..]);
    assert!(sender.teardown().await.expect("teardown").is_ok());
}

#[tokio::test]
async fn a_realtime_stream_reports_the_length_the_sender_named_before_it_began()
{
    // What a sender does: it says where the track starts and ends, a track of
    // 200 seconds, and only then sets the stream up. The length is on the
    // events from the first second of audio.
    let frames = include_bytes!("data/tone_lr_alac.frames");
    let frames = parse_frames(frames);
    let (factory, _pcm) = capture();
    let mut h = start(factory, CountingGate::new(false)).await;
    let mut sender = Sender::connect(h.addr, "3939").await.expect("pair");
    sender.fp_setup().await.expect("fp-setup");
    assert!(sender.setup_event().await.expect("setup 1").is_ok());
    let first = evo_airplay::sender::REALTIME_FIRST_TIMESTAMP;
    let progress = sender
        .set_progress(first, first, first + 200 * 44_100)
        .await
        .expect("progress");
    assert!(progress.is_ok(), "{}", progress.status);
    let (reply, ports) = sender.setup_realtime(&KEY).await.expect("setup 2");
    assert!(reply.is_ok(), "{}", reply.status);
    assert!(sender.record().await.expect("record").is_ok());
    let mut channel = sender
        .open_realtime(ports.expect("ports"), &KEY)
        .await
        .expect("open");
    for frame in &frames[..200] {
        channel.send_frame(frame).await.expect("send");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let reported = wait_event(&mut h.events, |e| {
        matches!(e, Event::Progress { duration, .. }
            if *duration == Duration::from_secs(200))
    })
    .await;
    let Event::Progress { elapsed, .. } = reported else {
        unreachable!()
    };
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    assert!(sender.teardown().await.expect("teardown").is_ok());
}
