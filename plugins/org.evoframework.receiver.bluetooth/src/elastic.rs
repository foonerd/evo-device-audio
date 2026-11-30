// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The buffer between the radio and the speaker.
//!
//! The source decides when audio arrives; the output decides when it is
//! used. The two clocks are never quite the same, so left alone the gap
//! between them either grows without end or runs dry. This buffer holds
//! about a tenth of a second, so jitter on the link does not reach the ear,
//! and keeps it there:
//!
//! * the writer does not start until a tenth of a second has gathered, and
//!   after it has run dry it waits for that much again, playing quiet
//!   meanwhile, so a dry spell is one clean gap and not a stutter;
//! * if the source runs ahead and more than three tenths of a second has
//!   gathered, the oldest ten milliseconds are dropped (a *slip*), which keeps
//!   the delay bounded; every slip is counted.
//!
//! Samples are interleaved stereo `i16`. All sizes are whole frames.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Stereo samples in a millisecond at 44.1 kHz, rounded to a whole frame.
const fn ms(n: usize) -> usize {
    (44_100 * n / 1000) * 2
}

/// How much must gather before audio starts: 100 ms.
pub const PREBUFFER: usize = ms(100);
/// How much may gather before the oldest is dropped: 300 ms.
pub const HIGH: usize = ms(300);
/// How much is dropped at a time: 10 ms.
pub const SLIP: usize = ms(10);

/// What the buffer has done, for the log and the soak.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ElasticStats {
    /// Samples put in.
    pub pushed: u64,
    /// Samples taken out.
    pub popped: u64,
    /// Times the oldest audio was dropped to bring the delay back down.
    pub slips: u64,
    /// Times the buffer ran dry while playing.
    pub underruns: u64,
    /// The most that was ever held, in samples.
    pub max_fill: usize,
}

/// What a take from the buffer gave.
#[derive(Debug, PartialEq, Eq)]
pub enum Taken {
    /// Audio, a whole number of frames.
    Audio(Vec<i16>),
    /// Not enough has gathered yet to start (or restart) playing.
    Gathering,
    /// The buffer ran dry just now.
    Dry,
    /// The buffer is closed and empty: the stream is over.
    Closed,
}

struct State {
    queue: VecDeque<i16>,
    primed: bool,
    closed: bool,
    stats: ElasticStats,
}

/// The buffer. Shared between the task that fills it and the thread that
/// empties it.
pub struct Elastic {
    state: Mutex<State>,
    ready: Condvar,
}

impl Default for Elastic {
    fn default() -> Self {
        Self::new()
    }
}

impl Elastic {
    /// An empty buffer.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                primed: false,
                closed: false,
                stats: ElasticStats::default(),
            }),
            ready: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Add audio. If too much has gathered, the oldest is dropped.
    pub fn push(&self, samples: &[i16]) {
        let mut s = self.lock();
        if s.closed {
            return;
        }
        s.queue.extend(samples.iter().copied());
        s.stats.pushed += samples.len() as u64;
        if s.queue.len() > HIGH {
            let excess = s.queue.len() - HIGH;
            let drop = excess.div_ceil(SLIP) * SLIP;
            let drop = drop.min(s.queue.len());
            s.queue.drain(..drop);
            s.stats.slips += 1;
        }
        s.stats.max_fill = s.stats.max_fill.max(s.queue.len());
        drop(s);
        self.ready.notify_one();
    }

    /// Take up to `max` samples, waiting up to `wait` for something to say.
    pub fn take(&self, max: usize, wait: Duration) -> Taken {
        let mut s = self.lock();
        if !s.closed && s.queue.len() < if s.primed { 2 } else { PREBUFFER } {
            let (guard, _) = self
                .ready
                .wait_timeout(s, wait)
                .unwrap_or_else(PoisonError::into_inner);
            s = guard;
        }
        if s.queue.is_empty() && s.closed {
            return Taken::Closed;
        }
        if s.primed {
            if s.queue.len() < 2 {
                s.primed = false;
                s.stats.underruns += 1;
                return Taken::Dry;
            }
        } else if s.queue.len() >= PREBUFFER
            || (s.closed && !s.queue.is_empty())
        {
            s.primed = true;
        } else {
            return Taken::Gathering;
        }
        let n = max.min(s.queue.len()) / 2 * 2;
        let audio: Vec<i16> = s.queue.drain(..n).collect();
        s.stats.popped += n as u64;
        Taken::Audio(audio)
    }

    /// No more audio will come; what is held can still be taken.
    pub fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_all();
    }

    /// What the buffer has done so far.
    pub fn stats(&self) -> ElasticStats {
        self.lock().stats.clone()
    }

    /// Samples held now.
    pub fn fill(&self) -> usize {
        self.lock().queue.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(1);

    fn ramp(from: i16, n: usize) -> Vec<i16> {
        (0..n).map(|i| from.wrapping_add(i as i16)).collect()
    }

    #[test]
    fn nothing_plays_until_a_tenth_of_a_second_has_gathered() {
        let e = Elastic::new();
        e.push(&ramp(0, PREBUFFER - 2));
        assert_eq!(e.take(1024, SHORT), Taken::Gathering);
        e.push(&ramp(0, 2));
        assert!(
            matches!(e.take(1024, SHORT), Taken::Audio(a) if a.len() == 1024)
        );
    }

    #[test]
    fn a_taker_that_has_not_enough_waits_for_more_and_does_not_spin() {
        let e = Elastic::new();
        e.push(&ramp(0, PREBUFFER / 2));
        let t = std::time::Instant::now();
        assert_eq!(e.take(1024, Duration::from_millis(80)), Taken::Gathering);
        assert!(
            t.elapsed() >= Duration::from_millis(60),
            "it waited for the audio it needs: {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn what_goes_in_comes_out_in_order_and_whole_frames() {
        let e = Elastic::new();
        let data = ramp(0, PREBUFFER + 5_000);
        e.push(&data);
        let mut got = Vec::new();
        loop {
            match e.take(999, SHORT) {
                Taken::Audio(a) => {
                    assert_eq!(a.len() % 2, 0, "a whole number of frames");
                    got.extend(a);
                }
                Taken::Dry => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(got, data);
        assert_eq!(e.stats().underruns, 1);
        assert_eq!(e.stats().slips, 0);
        let st = e.stats();
        assert_eq!(st.pushed, data.len() as u64);
        assert_eq!(st.popped, data.len() as u64);
        assert_eq!(st.max_fill, data.len(), "the most that was ever held");
    }

    #[test]
    fn a_dry_spell_is_one_gap_and_playing_resumes_only_after_a_tenth_gathers() {
        let e = Elastic::new();
        e.push(&ramp(0, PREBUFFER));
        while matches!(e.take(2048, SHORT), Taken::Audio(_)) {}
        assert_eq!(e.stats().underruns, 1);
        // a little arrives: not enough to start again
        e.push(&ramp(0, 1_000));
        assert_eq!(e.take(1024, SHORT), Taken::Gathering);
        e.push(&ramp(0, PREBUFFER));
        assert!(matches!(e.take(1024, SHORT), Taken::Audio(_)));
        assert_eq!(e.stats().underruns, 1);
    }

    #[test]
    fn a_source_that_runs_ahead_loses_its_oldest_ten_milliseconds_and_the_slip_is_counted(
    ) {
        let e = Elastic::new();
        let a = ramp(0, HIGH);
        e.push(&a);
        assert_eq!(e.stats().slips, 0);
        e.push(&ramp(20_000, 100));
        assert_eq!(e.stats().slips, 1);
        assert_eq!(e.fill(), HIGH + 100 - SLIP);
        // what was dropped was the oldest
        let Taken::Audio(first) = e.take(8, SHORT) else {
            panic!()
        };
        assert_eq!(first, &a[SLIP..SLIP + 8]);
    }

    #[test]
    fn the_delay_stays_bounded_however_far_ahead_the_source_runs() {
        let e = Elastic::new();
        for i in 0..2_000 {
            e.push(&ramp(i, 4_410));
            assert!(e.fill() <= HIGH, "{} > {HIGH}", e.fill());
        }
        assert!(e.stats().slips > 100);
        assert!(e.stats().max_fill <= HIGH + 4_410);
    }

    #[test]
    fn closing_lets_what_is_held_play_out_then_says_closed() {
        let e = Elastic::new();
        e.push(&ramp(0, 600));
        e.close();
        assert!(
            matches!(e.take(1024, SHORT), Taken::Audio(a) if a.len() == 600)
        );
        assert_eq!(e.take(1024, SHORT), Taken::Closed);
        e.push(&ramp(0, 10));
        assert_eq!(
            e.take(1024, SHORT),
            Taken::Closed,
            "nothing is taken in after close"
        );
    }

    #[test]
    fn a_waiting_taker_is_woken_by_the_audio_that_makes_it_ready() {
        let e = std::sync::Arc::new(Elastic::new());
        let taker = {
            let e = e.clone();
            std::thread::spawn(move || e.take(1024, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        e.push(&ramp(0, PREBUFFER));
        let got = taker.join().unwrap();
        assert!(matches!(got, Taken::Audio(_)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn the_sizes_are_what_they_claim() {
        assert_eq!(PREBUFFER, 8_820);
        assert_eq!(HIGH, 26_460);
        assert_eq!(SLIP, 882);
        const { assert!(PREBUFFER % 2 == 0 && HIGH % 2 == 0 && SLIP % 2 == 0) };
    }
}
