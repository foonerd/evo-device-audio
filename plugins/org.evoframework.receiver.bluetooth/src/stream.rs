// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! One streaming session: a source plays, the player plays it.
//!
//! Everything that can refuse does so before the source is told yes. The
//! device must open, the player must take the capture, and only then is the
//! stream taken from the stack: a source whose stream is not taken waits, and
//! a phone never plays into a sink that cannot play it.
//!
//! While the stream runs, three things go on at once: a task reads packets and
//! turns them into the player's format ([`crate::pipeline`]); a thread moves
//! that audio into the device at the output's pace ([`crate::sink`], through
//! [`crate::elastic`]); and a watch checks the capture is still the player's,
//! which is how the operator's stop, next or previous on the glass ends the
//! stream. When it ends, the stream is given back before the capture is taken
//! out of the player.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::bluez::Bluez;
use crate::elastic::{Elastic, ElasticStats};
use crate::pipeline::{Pipeline, PipelineError, PipelineStats};
use crate::player::{Player, PlayerError, Tags, CALL_BUDGET};
use crate::sink::{run_writer, PcmOpener};

/// How long a draining stream may take to play out what it holds.
const DRAIN_BUDGET: Duration = Duration::from_secs(2);

/// How many answers in a row may be "the player is unavailable" before the
/// stream is ended: a player that is gone is a capture nobody plays.
const MISSES: u32 = 5;

/// A silence from the source longer than this (a lab source sends in bursts
/// about 60 ms apart, which is ordinary) is worth a line in the debug
/// log.
const QUIET_NOTE: Duration = Duration::from_millis(100);

/// What a stream needs from outside.
#[derive(Clone)]
pub struct Audio {
    /// The player.
    pub player: Arc<dyn Player>,
    /// The device.
    pub pcm: Arc<dyn PcmOpener>,
}

/// Why a stream was not taken.
pub mod refusal {
    /// The device could not be opened.
    pub const LOOPBACK: &str = "loopback_unavailable";
    /// The player is playing another capture.
    pub const BUSY: &str = "capture_busy";
    /// The player would not take the capture.
    pub const PLAYBACK: &str = "playback_refused";
    /// The stack would not hand over the stream.
    pub const TRANSPORT: &str = "transport_refused";
}

/// Why a running stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The source stopped or the link went.
    SourceEnded,
    /// The player took the capture away (the operator stopped it).
    PlayerEnded,
    /// The player stopped answering.
    PlayerGone,
    /// The device failed.
    DeviceFailed(String),
    /// The source streams at a rate the sink does not serve.
    UnsupportedRate(u32),
}

impl End {
    /// Whether what is held should be played out before the device is
    /// closed: yes when the source simply finished.
    pub fn drains(&self) -> bool {
        matches!(self, End::SourceEnded)
    }
}

/// A stream ended on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// Which stream, so a late note for an earlier one is ignored.
    pub id: u64,
    /// Why.
    pub end: End,
}

/// A running stream.
pub struct Stream {
    id: u64,
    path: String,
    bluez: Arc<dyn Bluez>,
    stop: Arc<AtomicBool>,
    buffer: Arc<Elastic>,
    reader: JoinHandle<()>,
    watch: JoinHandle<()>,
    writer: Option<std::thread::JoinHandle<()>>,
    stats: Arc<Mutex<PipelineStats>>,
    /// What the capture is to show; the watcher states it to the player now
    /// and again every tick.
    tags: tokio::sync::watch::Sender<Tags>,
    /// Where the phone is in its track; the watcher tells the player every
    /// tick.
    progress: tokio::sync::watch::Sender<Option<ProgressSample>>,
}

/// Where a phone's track was at the moment it was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressSample {
    /// How far into the track, in milliseconds, when it was read.
    pub position_ms: u64,
    /// How long the track is, in milliseconds. Never zero.
    pub duration_ms: u64,
    /// When it was read.
    pub sampled_at: tokio::time::Instant,
    /// Whether the phone's player was playing then, so the position moves.
    pub playing: bool,
}

impl ProgressSample {
    /// How far into the track the phone is now, held to the track's length.
    pub fn elapsed_ms(&self) -> u64 {
        let moved = if self.playing {
            u64::try_from(self.sampled_at.elapsed().as_millis())
                .unwrap_or(u64::MAX)
        } else {
            0
        };
        self.position_ms.saturating_add(moved).min(self.duration_ms)
    }
}

impl Stream {
    /// Take the stream at `path`. Returns the code of what refused it.
    pub async fn start(
        audio: &Audio,
        bluez: Arc<dyn Bluez>,
        path: &str,
        device_name: &str,
        id: u64,
        notes: UnboundedSender<Note>,
        watch_every: Duration,
    ) -> Result<Stream, &'static str> {
        // 1. the device
        let opener = audio.pcm.clone();
        let pcm = match tokio::task::spawn_blocking(move || opener.open()).await
        {
            Ok(Ok(pcm)) => pcm,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "the Loopback device did not open");
                return Err(refusal::LOOPBACK);
            }
            Err(_) => return Err(refusal::LOOPBACK),
        };

        // 2. the player
        let tags = Tags::for_device(device_name);
        let asked =
            tokio::time::timeout(CALL_BUDGET, audio.player.play_capture(&tags))
                .await;
        match asked {
            Ok(Ok(())) => {}
            Ok(Err(PlayerError::Busy)) => {
                drop(pcm);
                return Err(refusal::BUSY);
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "the player did not take the capture");
                drop(pcm);
                return Err(refusal::PLAYBACK);
            }
            Err(_) => {
                drop(pcm);
                return Err(refusal::PLAYBACK);
            }
        }

        // 3. the writer is ready before the stream is taken
        let stop = Arc::new(AtomicBool::new(false));
        let buffer = Arc::new(Elastic::new());
        let writer = {
            let (buffer, stop, notes) =
                (buffer.clone(), stop.clone(), notes.clone());
            std::thread::Builder::new()
                .name("bt-loopback-writer".into())
                .spawn(move || {
                    run_writer(pcm, buffer, stop, move |why| {
                        let _ = notes.send(Note {
                            id,
                            end: End::DeviceFailed(why),
                        });
                    })
                })
                .ok()
        };
        let Some(writer) = writer else {
            let _ = audio.player.end_capture().await;
            return Err(refusal::LOOPBACK);
        };

        // 4. the stream itself
        let mut transport = match bluez.open_transport(path).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "the stack would not hand over the stream");
                stop.store(true, Ordering::Release);
                buffer.close();
                let _ =
                    tokio::task::spawn_blocking(move || writer.join()).await;
                let _ = tokio::time::timeout(
                    CALL_BUDGET,
                    audio.player.end_capture(),
                )
                .await;
                return Err(refusal::TRANSPORT);
            }
        };

        let stats = Arc::new(Mutex::new(PipelineStats::default()));
        let reader = {
            let (buffer, stats, notes) =
                (buffer.clone(), stats.clone(), notes.clone());
            tokio::spawn(async move {
                let mut pipeline = Pipeline::new();
                let mut out: Vec<i16> = Vec::with_capacity(8192);
                let mut last_at: Option<tokio::time::Instant> = None;
                let mut max_gap = Duration::ZERO;
                let end = loop {
                    match transport.recv().await {
                        Ok(Some(packet)) => {
                            let now = tokio::time::Instant::now();
                            if let Some(before) = last_at {
                                let gap = now - before;
                                max_gap = max_gap.max(gap);
                                if gap > QUIET_NOTE {
                                    tracing::debug!(
                                        gap_ms = gap.as_millis() as u64,
                                        "the source went quiet for a moment"
                                    );
                                }
                            }
                            last_at = Some(now);
                            out.clear();
                            match pipeline.push(&packet, &mut out) {
                                Ok(()) => {
                                    if !out.is_empty() {
                                        buffer.push(&out);
                                    }
                                    let mut seen = pipeline.stats().clone();
                                    seen.max_gap_ms =
                                        max_gap.as_millis() as u64;
                                    *stats.lock().unwrap_or_else(
                                        PoisonError::into_inner,
                                    ) = seen;
                                }
                                Err(PipelineError::UnsupportedRate(hz)) => {
                                    break End::UnsupportedRate(hz)
                                }
                            }
                        }
                        Ok(None) | Err(_) => break End::SourceEnded,
                    }
                };
                let _ = notes.send(Note { id, end });
            })
        };

        let (tags_tx, tags_rx) = tokio::sync::watch::channel(tags);
        let (progress_tx, progress_rx) = tokio::sync::watch::channel(None);
        let watch = tokio::spawn(watch_capture(
            audio.player.clone(),
            tags_rx,
            progress_rx,
            watch_every,
            id,
            notes,
        ));

        Ok(Stream {
            id,
            path: path.to_string(),
            bluez,
            stop,
            buffer,
            reader,
            watch,
            writer: Some(writer),
            stats,
            tags: tags_tx,
            progress: progress_tx,
        })
    }

    /// Say where the phone is in its track, or that it says nothing. The
    /// player is told at the next tick.
    pub fn set_progress(&self, progress: Option<ProgressSample>) {
        self.progress.send_replace(progress);
    }

    /// Change what the capture shows. The player is told at once and then
    /// at every tick, so a player that lost the tags gets them back.
    pub fn set_tags(&self, tags: Tags) {
        self.tags.send_replace(tags);
    }

    /// What the capture shows now.
    pub fn tags(&self) -> Tags {
        self.tags.borrow().clone()
    }

    /// This stream's number.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The transport the stream was taken from.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// What the pipeline has seen so far.
    pub fn pipeline_stats(&self) -> PipelineStats {
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// What the buffer has done so far.
    pub fn buffer_stats(&self) -> ElasticStats {
        self.buffer.stats()
    }

    async fn join_writer(&mut self, within: Duration) {
        if let Some(w) = self.writer.take() {
            let joined = tokio::task::spawn_blocking(move || w.join());
            if tokio::time::timeout(within, joined).await.is_err() {
                tracing::warn!("the Loopback writer did not stop in time");
            }
        }
    }

    /// End the stream: stop reading, play out what is held if `drain`, give
    /// the stream back to the stack, then take the capture out of the player.
    pub async fn finish(mut self, drain: bool, audio: &Audio) {
        self.watch.abort();
        self.reader.abort();
        let _ = (&mut self.reader).await;
        if drain {
            self.buffer.close();
            self.join_writer(DRAIN_BUDGET).await;
        }
        self.stop.store(true, Ordering::Release);
        self.buffer.close();
        self.join_writer(Duration::from_secs(3)).await;
        self.bluez.release_transport(&self.path).await;
        match tokio::time::timeout(CALL_BUDGET, audio.player.end_capture())
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "the capture was not taken out of the player")
            }
            Err(_) => tracing::warn!(
                "the capture was not taken out of the player in time"
            ),
        }
        let (p, b) = (self.pipeline_stats(), self.buffer_stats());
        tracing::info!(
            packets = p.packets,
            frames = p.frames,
            lost_packets = p.lost_packets,
            bad_packets = p.bad_packets,
            bad_frames = p.bad_frames,
            restarts = p.restarts,
            concealed = p.concealed,
            rate = ?p.rate,
            slips = b.slips,
            underruns = b.underruns,
            max_gap_ms = p.max_gap_ms,
            max_fill_ms = b.max_fill / 88,
            "bluetooth stream ended"
        );
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // A stream dropped without `finish` (the runtime going away) still
        // stops its thread and tasks.
        self.stop.store(true, Ordering::Release);
        self.buffer.close();
        self.reader.abort();
        self.watch.abort();
    }
}

/// Check, now and then, that the capture is still the player's, and restate
/// the tags (the player writes them only when they differ).
async fn watch_capture(
    player: Arc<dyn Player>,
    mut tags: tokio::sync::watch::Receiver<Tags>,
    progress: tokio::sync::watch::Receiver<Option<ProgressSample>>,
    every: Duration,
    id: u64,
    notes: UnboundedSender<Note>,
) {
    let mut misses = 0u32;
    loop {
        // a change is stated at once; otherwise at the next tick
        tokio::select! {
            _ = tokio::time::sleep(every) => {}
            changed = tags.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
        let now = tags.borrow_and_update().clone();
        match player.set_capture_tags(&now).await {
            Ok(()) => {
                misses = 0;
                let sample = *progress.borrow();
                if let Some(sample) = sample {
                    if let Err(e) = player
                        .set_capture_progress(
                            sample.elapsed_ms(),
                            sample.duration_ms,
                        )
                        .await
                    {
                        tracing::debug!(error = %e, "the capture's progress was not taken");
                    }
                }
            }
            Err(PlayerError::Absent) => {
                tracing::info!(
                    "the player ended the capture; ending the stream"
                );
                let _ = notes.send(Note {
                    id,
                    end: End::PlayerEnded,
                });
                return;
            }
            Err(e) => {
                misses += 1;
                tracing::debug!(error = %e, misses, "the capture check failed");
                if misses >= MISSES {
                    tracing::warn!(
                        "the player is not answering; ending the stream"
                    );
                    let _ = notes.send(Note {
                        id,
                        end: End::PlayerGone,
                    });
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bluez::fake::{adapter, FakeBluez};
    use crate::player::fake::{Call, FakePlayer};
    use crate::sink::fake::{FakeOpener, FakePcm};
    use crate::testdata::*;
    use tokio::sync::mpsc::unbounded_channel;

    const PATH: &str = "/org/bluez/hci0/dev_E0_8F_4C_9E_A7_72/fd1";

    struct Rig {
        audio: Audio,
        player: Arc<FakePlayer>,
        opener: Arc<FakeOpener>,
        bt: Arc<FakeBluez>,
        written: Arc<Mutex<Vec<i16>>>,
    }

    fn rig() -> Rig {
        let (pcm, written) = FakePcm::new();
        let opener = FakeOpener::with(pcm);
        let player = FakePlayer::new();
        let bt = FakeBluez::new(Some(adapter(true)));
        Rig {
            audio: Audio {
                player: player.clone(),
                pcm: opener.clone(),
            },
            player,
            opener,
            bt,
            written,
        }
    }

    async fn start(
        r: &Rig,
    ) -> (
        Result<Stream, &'static str>,
        tokio::sync::mpsc::UnboundedReceiver<Note>,
        crate::bluez::fake::Link,
    ) {
        let link = r.bt.add_transport(PATH);
        let (tx, rx) = unbounded_channel();
        let s = Stream::start(
            &r.audio,
            r.bt.clone(),
            PATH,
            "Test phone",
            7,
            tx,
            Duration::from_millis(50),
        )
        .await;
        (s, rx, link)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn everything_that_can_refuse_does_so_before_the_stream_is_taken() {
        let r = rig();
        let (s, _rx, _link) = start(&r).await;
        assert!(s.is_ok());
        // the order: the device opened, the player asked (with the device's name), then the stream
        assert_eq!(r.opener.opens.load(Ordering::SeqCst), 1);
        assert_eq!(
            r.player.calls()[0],
            Call::Play(Tags::for_device("Test phone"))
        );
        assert_eq!(r.bt.st.lock().unwrap().acquired, [PATH]);
        s.unwrap().finish(false, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_that_will_not_open_leaves_the_stream_unacquired_and_the_player_unasked(
    ) {
        let mut r = rig();
        r.opener = FakeOpener::failing("no Loopback");
        r.audio.pcm = r.opener.clone();
        let (s, _rx, _link) = start(&r).await;
        assert_eq!(s.err(), Some(refusal::LOOPBACK));
        assert!(r.player.calls().is_empty());
        assert!(r.bt.st.lock().unwrap().acquired.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_capture_playing_leaves_the_stream_unacquired_and_nothing_queued(
    ) {
        let r = rig();
        *r.player.play_error.lock().unwrap() = Some(PlayerError::Busy);
        let (s, _rx, _link) = start(&r).await;
        assert_eq!(s.err(), Some(refusal::BUSY));
        assert!(r.bt.st.lock().unwrap().acquired.is_empty());
        assert_eq!(
            r.player.count(|c| matches!(c, Call::End)),
            0,
            "nothing was queued, so nothing is taken out"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_player_that_will_not_take_the_capture_leaves_the_stream_unacquired(
    ) {
        for e in [
            PlayerError::Unavailable("down".into()),
            PlayerError::Refused("no".into()),
            PlayerError::Idle,
        ] {
            let r = rig();
            *r.player.play_error.lock().unwrap() = Some(e.clone());
            let (s, _rx, _link) = start(&r).await;
            assert_eq!(s.err(), Some(refusal::PLAYBACK), "{e:?}");
            assert!(r.bt.st.lock().unwrap().acquired.is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stack_that_will_not_hand_over_the_stream_leaves_nothing_in_the_player(
    ) {
        let r = rig();
        r.bt.st.lock().unwrap().refuse_acquire = true;
        let (s, _rx, _link) = start(&r).await;
        assert_eq!(s.err(), Some(refusal::TRANSPORT));
        assert_eq!(
            r.player.count(|c| matches!(c, Call::End)),
            1,
            "the capture that was queued is taken out"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_plays_through_to_the_device_exactly_as_the_reference_decoded_it(
    ) {
        let r = rig();
        let (s, mut rx, link) = start(&r).await;
        let s = s.unwrap();
        let (frames, expected) = vector(XQ_44K);
        for pk in packets(&split(&frames), 3, 100) {
            link.send(pk);
        }
        link.hang_up();
        let note = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            note,
            Note {
                id: 7,
                end: End::SourceEnded
            }
        );
        assert!(note.end.drains());
        assert_eq!(
            s.pipeline_stats().frames,
            24,
            "the stream says what it saw"
        );
        assert_eq!(s.buffer_stats().pushed, expected.len() as u64);
        s.finish(true, &r.audio).await;
        assert_eq!(*r.written.lock().unwrap(), expected);
        // given back before the capture is taken out
        assert_eq!(r.bt.st.lock().unwrap().released, [PATH]);
        assert_eq!(r.player.calls().last(), Some(&Call::End));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ending_at_once_does_not_wait_for_what_is_held_and_is_prompt() {
        let mut r = rig();
        let (mut pcm, _written) = FakePcm::new();
        pcm.full_every = 1; // the device never has room
        r.opener = FakeOpener::with(pcm);
        r.audio.pcm = r.opener.clone();
        let (s, _rx, link) = start(&r).await;
        let s = s.unwrap();
        let (frames, _) = vector(XQ_44K);
        for pk in packets(&split(&frames), 3, 0) {
            link.send(pk);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t = std::time::Instant::now();
        s.finish(false, &r.audio).await;
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert_eq!(r.player.calls().last(), Some(&Call::End));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_operator_stopping_the_capture_ends_the_stream() {
        let r = rig();
        let (s, mut rx, _link) = start(&r).await;
        let s = s.unwrap();
        *r.player.tags_error.lock().unwrap() = Some(PlayerError::Absent);
        let note = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(note.end, End::PlayerEnded);
        assert!(!note.end.drains());
        s.finish(false, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_player_that_stops_answering_ends_the_stream_after_a_few_misses()
    {
        let r = rig();
        let (s, mut rx, _link) = start(&r).await;
        let s = s.unwrap();
        *r.player.tags_error.lock().unwrap() =
            Some(PlayerError::Unavailable("gone".into()));
        let note = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(note.end, End::PlayerGone);
        assert_eq!(
            r.player.count(|c| matches!(c, Call::Tags(_))),
            MISSES as usize,
            "ended on the fifth miss in a row, not before and not after"
        );
        s.finish(false, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_miss_is_forgiven_by_the_next_answer() {
        let r = rig();
        let e = || Some(PlayerError::Unavailable("busy".into()));
        // four misses, an answer, four misses: never five in a row
        r.player.tags_script.lock().unwrap().extend([
            e(),
            e(),
            e(),
            e(),
            None,
            e(),
            e(),
            e(),
            e(),
        ]);
        let (s, mut rx, _link) = start(&r).await;
        let s = s.unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(rx.try_recv().is_err(), "the stream was not ended");
        assert!(r.player.count(|c| matches!(c, Call::Tags(_))) > 9);
        s.finish(false, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_that_fails_ends_the_stream_as_a_source_that_stopped() {
        let r = rig();
        let (s, mut rx, link) = start(&r).await;
        let s = s.unwrap();
        link.fail();
        let note = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(note.end, End::SourceEnded, "what is held still plays out");
        s.finish(true, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_player_that_never_answers_leaves_the_stream_unacquired() {
        let r = rig();
        r.player
            .hang_play
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (s, _rx, _link) = start(&r).await;
        assert_eq!(s.err(), Some(refusal::PLAYBACK));
        assert!(r.bt.st.lock().unwrap().acquired.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_longest_silence_from_the_source_is_measured() {
        let r = rig();
        let (s, _rx, link) = start(&r).await;
        let s = s.unwrap();
        let (frames, _) = vector(XQ_44K);
        let pk = packets(&split(&frames), 4, 0);
        link.send(pk[0].clone());
        link.send(pk[1].clone());
        tokio::time::sleep(Duration::from_millis(250)).await;
        link.send(pk[2].clone());
        link.send(pk[3].clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        let gap = s.pipeline_stats().max_gap_ms;
        assert!((230..=500).contains(&gap), "the 250 ms silence: {gap}");
        s.finish(false, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_tags_are_restated_while_the_stream_runs() {
        let r = rig();
        let (s, _rx, _link) = start(&r).await;
        let s = s.unwrap();
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert!(r.player.count(|c| matches!(c, Call::Tags(t) if *t == Tags::for_device("Test phone"))) >= 3);
        s.finish(false, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rate_the_sink_does_not_serve_ends_the_stream_with_that_reason() {
        let r = rig();
        let (s, mut rx, link) = start(&r).await;
        let s = s.unwrap();
        let (frames, _) = vector(RATE_32K);
        link.send(packets(&split(&frames), 4, 0).remove(0));
        let note = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(note.end, End::UnsupportedRate(32_000));
        s.finish(false, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_that_fails_under_a_running_stream_ends_it_with_the_reason(
    ) {
        let mut r = rig();
        let (mut pcm, _written) = FakePcm::new();
        pcm.fail_after = Some(1);
        r.opener = FakeOpener::with(pcm);
        r.audio.pcm = r.opener.clone();
        let (s, mut rx, link) = start(&r).await;
        let s = s.unwrap();
        let (frames, _) = vector(REAL_48K);
        for pk in packets(&split(&frames), 8, 0) {
            link.send(pk);
        }
        let note = loop {
            let n = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(n.end, End::DeviceFailed(_)) {
                break n;
            }
        };
        assert!(
            matches!(note.end, End::DeviceFailed(why) if why.contains("gone"))
        );
        s.finish(false, &r.audio).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_dropped_without_finishing_still_stops_its_thread() {
        let r = rig();
        let (s, _rx, _link) = start(&r).await;
        let s = s.unwrap();
        let stop = s.stop.clone();
        drop(s);
        assert!(stop.load(Ordering::Acquire));
    }
}
