// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! Where decoded audio goes: the reserved Loopback substream.
//!
//! The stream's audio is written to the playback end of a substream the sink
//! reserves for itself (`hw:Loopback,0,5`); the player plays the capture end of
//! the same substream as a queue item. Nothing here opens `pcm.evo`, which the
//! output pipeline holds for good.
//!
//! A write never blocks without end: it waits in short slices and looks at the
//! stop signal between them, so ending a stream always joins.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::elastic::{Elastic, Taken};

/// The reserved playback substream: Loopback card, device 0, substream 5.
pub const DEVICE: &str = "hw:Loopback,0,5";

/// How long one wait for room in the device lasts before the stop signal is
/// looked at again.
pub const WAIT_SLICE: Duration = Duration::from_millis(100);

/// Frames written at a time: about 23 ms.
pub const CHUNK_FRAMES: usize = 1024;

/// Quiet written while the buffer is dry or gathering, so the player's clock
/// keeps running and the device does not underrun: 10 ms.
const QUIET_FRAMES: usize = 441;

/// What a device write can say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PcmError {
    /// The device has no room right now; wait and try again.
    Full,
    /// The device ran dry and has been made ready again; try again.
    Underrun,
    /// The device failed for good.
    Failed(String),
}

/// A playback device, as the writer needs it.
pub trait Pcm: Send + 'static {
    /// Write as many of `samples` as fit without blocking; the number of
    /// samples taken is returned. A whole number of frames is taken.
    fn write(&mut self, samples: &[i16]) -> Result<usize, PcmError>;
    /// Wait up to `slice` for room. A device that ran dry while waited on is
    /// made ready again and this returns `Ok`; only a device that is really
    /// gone fails.
    fn wait(&mut self, slice: Duration) -> Result<(), PcmError>;
}

/// Why a device could not be opened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct OpenError(pub String);

/// Opens the device for a stream.
pub trait PcmOpener: Send + Sync + 'static {
    /// Open the playback device at 44.1 kHz stereo, signed 16-bit. The stream
    /// is left unacquired if this fails.
    fn open(&self) -> Result<Box<dyn Pcm>, OpenError>;
}

/// The opener a build without ALSA has: every stream is left unacquired, so
/// the sink is never connected to a phone that then plays into nothing.
pub struct NoAlsa;

impl PcmOpener for NoAlsa {
    fn open(&self) -> Result<Box<dyn Pcm>, OpenError> {
        Err(OpenError("this build has no ALSA support".into()))
    }
}

/// The opener the running plugin uses.
pub fn production_opener() -> Arc<dyn PcmOpener> {
    #[cfg(feature = "alsa-substrate")]
    {
        Arc::new(alsa_device::LoopbackOpener)
    }
    #[cfg(not(feature = "alsa-substrate"))]
    {
        Arc::new(NoAlsa)
    }
}

/// Write all of `samples`, waiting for room as needed. Returns `false` when
/// the stop signal was raised or the device failed (`fail` is told why).
fn write_all(
    pcm: &mut dyn Pcm,
    mut rest: &[i16],
    stop: &AtomicBool,
    fail: &mut dyn FnMut(String),
) -> bool {
    while !rest.is_empty() {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match pcm.write(rest) {
            Ok(0) | Err(PcmError::Full) => {
                if let Err(PcmError::Failed(why)) = pcm.wait(WAIT_SLICE) {
                    fail(why);
                    return false;
                }
            }
            Ok(n) => rest = &rest[n.min(rest.len())..],
            Err(PcmError::Underrun) => {}
            Err(PcmError::Failed(why)) => {
                fail(why);
                return false;
            }
        }
    }
    true
}

/// Move audio from the buffer to the device until the stream ends, the stop
/// signal is raised or the device fails. Runs on its own thread.
///
/// Quiet is written when the buffer has nothing to give, but only once audio
/// has started: before that the device is left alone.
pub fn run_writer(
    mut pcm: Box<dyn Pcm>,
    buffer: Arc<Elastic>,
    stop: Arc<AtomicBool>,
    mut fail: impl FnMut(String),
) {
    let quiet = vec![0i16; QUIET_FRAMES * 2];
    let mut started = false;
    while !stop.load(Ordering::Acquire) {
        match buffer.take(CHUNK_FRAMES * 2, Duration::from_millis(20)) {
            Taken::Audio(chunk) => {
                started = true;
                if !write_all(pcm.as_mut(), &chunk, &stop, &mut fail) {
                    return;
                }
            }
            Taken::Gathering | Taken::Dry => {
                if started && !write_all(pcm.as_mut(), &quiet, &stop, &mut fail)
                {
                    return;
                }
            }
            Taken::Closed => return,
        }
    }
}

#[cfg(feature = "alsa-substrate")]
mod alsa_device {
    use super::{OpenError, Pcm, PcmError, PcmOpener, DEVICE};
    use alsa::pcm::{Access, Format, HwParams, PCM};
    use alsa::{Direction, ValueOr};
    use std::time::Duration;

    /// Frames per period and in the buffer: about 23 ms and 186 ms at
    /// 44.1 kHz. Small enough to add little delay, large enough to ride out
    /// scheduling jitter.
    const PERIOD_FRAMES: alsa::pcm::Frames = 1024;
    const BUFFER_FRAMES: alsa::pcm::Frames = 8192;
    const RATE: u32 = 44_100;
    const CHANNELS: u32 = 2;

    pub(super) struct LoopbackOpener;

    impl PcmOpener for LoopbackOpener {
        fn open(&self) -> Result<Box<dyn Pcm>, OpenError> {
            let pcm = PCM::new(DEVICE, Direction::Playback, true)
                .map_err(|e| OpenError(format!("open {DEVICE}: {e}")))?;
            {
                let hw = HwParams::any(&pcm)
                    .map_err(|e| OpenError(format!("{DEVICE}: {e}")))?;
                let set = |what: &str, r: alsa::Result<()>| {
                    r.map_err(|e| OpenError(format!("{DEVICE}: {what}: {e}")))
                };
                set("channels", hw.set_channels(CHANNELS))?;
                set("rate", hw.set_rate(RATE, ValueOr::Nearest))?;
                set("format", hw.set_format(Format::s16()))?;
                set("access", hw.set_access(Access::RWInterleaved))?;
                set(
                    "period",
                    hw.set_period_size_near(PERIOD_FRAMES, ValueOr::Nearest)
                        .map(|_| ()),
                )?;
                set(
                    "buffer",
                    hw.set_buffer_size_near(BUFFER_FRAMES).map(|_| ()),
                )?;
                set("hw_params", pcm.hw_params(&hw))?;
                let got = hw.get_rate().unwrap_or(0);
                if got != RATE {
                    return Err(OpenError(format!(
                        "{DEVICE} runs at {got} Hz, not {RATE} Hz"
                    )));
                }
            }
            Ok(Box::new(AlsaPcm { pcm }))
        }
    }

    struct AlsaPcm {
        pcm: PCM,
    }

    impl AlsaPcm {
        /// Put a device error right (an underrun or a suspend are routine on a
        /// loaded machine); `Underrun` says it was, `Failed` says it was not.
        fn recovered(&self, e: alsa::Error) -> PcmError {
            match self.pcm.try_recover(e, true) {
                Ok(()) => PcmError::Underrun,
                Err(e) => PcmError::Failed(e.to_string()),
            }
        }
    }

    impl Pcm for AlsaPcm {
        fn write(&mut self, samples: &[i16]) -> Result<usize, PcmError> {
            let whole = samples.len() - samples.len() % CHANNELS as usize;
            if whole == 0 {
                return Ok(samples.len());
            }
            let io = self
                .pcm
                .io_i16()
                .map_err(|e| PcmError::Failed(e.to_string()))?;
            match io.writei(&samples[..whole]) {
                Ok(frames) => Ok(frames * CHANNELS as usize),
                Err(e) if e.errno() == EAGAIN => Err(PcmError::Full),
                Err(e) => Err(self.recovered(e)),
            }
        }

        fn wait(&mut self, slice: Duration) -> Result<(), PcmError> {
            let ms = u32::try_from(slice.as_millis()).unwrap_or(u32::MAX);
            match self.pcm.wait(Some(ms)) {
                Ok(_) => Ok(()),
                // The device can run dry (or be suspended) while it is waited
                // on, not only while it is written: that costs a moment of
                // silence, not the stream.
                Err(e) => match self.recovered(e) {
                    PcmError::Underrun => Ok(()),
                    failed => Err(failed),
                },
            }
        }
    }

    /// `EAGAIN` on Linux: the device is non-blocking and has no room.
    const EAGAIN: i32 = 11;
}

/// A scripted device for the writer's tests.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    /// Records what is written; can be told to be full, to fail, or to be
    /// slow.
    pub struct FakePcm {
        pub written: Arc<Mutex<Vec<i16>>>,
        /// Samples taken per write call at most.
        pub per_call: usize,
        /// Every n-th write says the device is full.
        pub full_every: usize,
        /// Fail for good after this many writes.
        pub fail_after: Option<usize>,
        pub calls: usize,
        pub delay: Duration,
        /// Every n-th write is an underrun the device recovered from.
        pub underrun_every: usize,
        /// Waiting for room fails for good.
        pub wait_fails: bool,
    }

    impl FakePcm {
        /// Another device with the same behaviour that writes to the same
        /// place: what opening the real device again gives.
        pub fn duplicate(&self) -> FakePcm {
            FakePcm {
                written: self.written.clone(),
                per_call: self.per_call,
                full_every: self.full_every,
                fail_after: self.fail_after,
                calls: 0,
                delay: self.delay,
                underrun_every: self.underrun_every,
                wait_fails: self.wait_fails,
            }
        }

        pub fn new() -> (Self, Arc<Mutex<Vec<i16>>>) {
            let written = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    written: written.clone(),
                    per_call: usize::MAX,
                    full_every: 0,
                    fail_after: None,
                    calls: 0,
                    delay: Duration::ZERO,
                    underrun_every: 0,
                    wait_fails: false,
                },
                written,
            )
        }
    }

    impl Pcm for FakePcm {
        fn write(&mut self, samples: &[i16]) -> Result<usize, PcmError> {
            self.calls += 1;
            if self.fail_after.is_some_and(|n| self.calls > n) {
                return Err(PcmError::Failed("the device is gone".into()));
            }
            if self.full_every != 0 && self.calls % self.full_every == 0 {
                return Err(PcmError::Full);
            }
            if self.underrun_every != 0 && self.calls % self.underrun_every == 0
            {
                return Err(PcmError::Underrun);
            }
            std::thread::sleep(self.delay);
            let n = samples.len().min(self.per_call) / 2 * 2;
            self.written
                .lock()
                .unwrap()
                .extend_from_slice(&samples[..n]);
            Ok(n)
        }
        fn wait(&mut self, slice: Duration) -> Result<(), PcmError> {
            if self.wait_fails {
                return Err(PcmError::Failed("the wait failed".into()));
            }
            std::thread::sleep(slice.min(Duration::from_millis(2)));
            Ok(())
        }
    }

    /// An opener that hands out one scripted device, or an error.
    pub struct FakeOpener {
        pub pcm: Mutex<Option<Box<dyn Pcm>>>,
        /// When set, every open gives a new device like this one.
        pub template: Mutex<Option<FakePcm>>,
        pub error: Mutex<Option<OpenError>>,
        pub opens: std::sync::atomic::AtomicUsize,
    }

    impl FakeOpener {
        /// Every open gives a new device like `template`.
        pub fn repeating(template: FakePcm) -> Arc<Self> {
            Arc::new(Self {
                pcm: Mutex::new(None),
                template: Mutex::new(Some(template)),
                error: Mutex::new(None),
                opens: Default::default(),
            })
        }

        pub fn with(pcm: impl Pcm) -> Arc<Self> {
            Arc::new(Self {
                pcm: Mutex::new(Some(Box::new(pcm))),
                template: Mutex::new(None),
                error: Mutex::new(None),
                opens: Default::default(),
            })
        }
        pub fn failing(why: &str) -> Arc<Self> {
            Arc::new(Self {
                pcm: Mutex::new(None),
                template: Mutex::new(None),
                error: Mutex::new(Some(OpenError(why.into()))),
                opens: Default::default(),
            })
        }
    }

    impl PcmOpener for FakeOpener {
        fn open(&self) -> Result<Box<dyn Pcm>, OpenError> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if let Some(e) = self.error.lock().unwrap().clone() {
                return Err(e);
            }
            if let Some(t) = self.template.lock().unwrap().as_ref() {
                return Ok(Box::new(t.duplicate()));
            }
            self.pcm
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| OpenError("the device is already open".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakePcm;
    use super::*;
    use crate::elastic::PREBUFFER;
    use std::sync::Mutex;

    fn ramp(from: i16, n: usize) -> Vec<i16> {
        (0..n).map(|i| from.wrapping_add(i as i16)).collect()
    }

    fn spawn_writer(
        pcm: FakePcm,
        buffer: &Arc<Elastic>,
    ) -> (
        std::thread::JoinHandle<()>,
        Arc<AtomicBool>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        let failures = Arc::new(Mutex::new(Vec::new()));
        let (b, s, f) = (buffer.clone(), stop.clone(), failures.clone());
        let h = std::thread::spawn(move || {
            run_writer(Box::new(pcm), b, s, move |why| {
                f.lock().unwrap().push(why)
            });
        });
        (h, stop, failures)
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..500 {
            if ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for: {what}");
    }

    #[test]
    fn audio_reaches_the_device_whole_and_in_order_even_when_the_device_is_slow_and_often_full(
    ) {
        let buffer = Arc::new(Elastic::new());
        let (mut pcm, written) = FakePcm::new();
        pcm.per_call = 300;
        pcm.full_every = 3;
        let (h, _stop, failures) = spawn_writer(pcm, &buffer);
        let data = ramp(1, PREBUFFER + 6_000);
        buffer.push(&data);
        buffer.close();
        h.join().unwrap();
        assert_eq!(*written.lock().unwrap(), data);
        assert!(failures.lock().unwrap().is_empty());
    }

    #[test]
    fn nothing_is_written_before_a_tenth_of_a_second_has_gathered() {
        let buffer = Arc::new(Elastic::new());
        let (pcm, written) = FakePcm::new();
        let (h, stop, _) = spawn_writer(pcm, &buffer);
        buffer.push(&ramp(0, PREBUFFER / 2));
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            written.lock().unwrap().is_empty(),
            "the device is left alone while gathering"
        );
        stop.store(true, Ordering::Release);
        h.join().unwrap();
    }

    #[test]
    fn a_dry_buffer_is_filled_with_quiet_once_audio_has_started_so_the_clock_runs_on(
    ) {
        let buffer = Arc::new(Elastic::new());
        let (pcm, written) = FakePcm::new();
        let (h, stop, _) = spawn_writer(pcm, &buffer);
        buffer.push(&ramp(100, PREBUFFER));
        wait_for("the audio is written", || {
            written.lock().unwrap().len() >= PREBUFFER
        });
        // now nothing more arrives: quiet follows
        wait_for("quiet follows", || {
            written.lock().unwrap().len() > PREBUFFER + 2_000
        });
        let w = written.lock().unwrap().clone();
        assert_eq!(&w[..PREBUFFER], &ramp(100, PREBUFFER)[..]);
        assert!(w[PREBUFFER..].iter().all(|&s| s == 0));
        stop.store(true, Ordering::Release);
        h.join().unwrap();
    }

    #[test]
    fn stopping_ends_the_writer_promptly_even_when_the_device_never_has_room() {
        let buffer = Arc::new(Elastic::new());
        let (mut pcm, _) = FakePcm::new();
        pcm.full_every = 1; // always full
        let (h, stop, _) = spawn_writer(pcm, &buffer);
        buffer.push(&ramp(0, PREBUFFER * 2));
        std::thread::sleep(Duration::from_millis(100));
        let t = std::time::Instant::now();
        stop.store(true, Ordering::Release);
        h.join().unwrap();
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn a_device_that_fails_for_good_ends_the_writer_and_says_why() {
        let buffer = Arc::new(Elastic::new());
        let (mut pcm, _) = FakePcm::new();
        pcm.fail_after = Some(2);
        pcm.per_call = 100;
        let (h, _stop, failures) = spawn_writer(pcm, &buffer);
        buffer.push(&ramp(0, PREBUFFER * 2));
        h.join().unwrap();
        assert_eq!(failures.lock().unwrap().len(), 1);
        assert!(failures.lock().unwrap()[0].contains("gone"));
    }

    #[test]
    fn a_device_underrun_that_recovered_does_not_end_the_writer() {
        let buffer = Arc::new(Elastic::new());
        let (mut pcm, written) = FakePcm::new();
        pcm.underrun_every = 2;
        pcm.per_call = 200;
        let (h, _stop, failures) = spawn_writer(pcm, &buffer);
        let data = ramp(1, PREBUFFER + 2_000);
        buffer.push(&data);
        buffer.close();
        h.join().unwrap();
        assert_eq!(*written.lock().unwrap(), data, "nothing lost or repeated");
        assert!(failures.lock().unwrap().is_empty());
    }

    #[test]
    fn a_device_that_cannot_even_be_waited_on_ends_the_writer_and_says_why() {
        let buffer = Arc::new(Elastic::new());
        let (mut pcm, _) = FakePcm::new();
        pcm.full_every = 1; // never any room
        pcm.wait_fails = true;
        let (h, _stop, failures) = spawn_writer(pcm, &buffer);
        buffer.push(&ramp(0, PREBUFFER * 2));
        h.join().unwrap();
        let f = failures.lock().unwrap();
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("wait failed"));
    }

    #[test]
    fn a_build_without_alsa_leaves_every_stream_unacquired() {
        assert!(NoAlsa.open().is_err());
        #[cfg(not(feature = "alsa-substrate"))]
        assert!(production_opener().open().is_err());
    }

    #[test]
    fn the_device_is_the_reserved_playback_substream() {
        assert_eq!(DEVICE, "hw:Loopback,0,5");
    }
}
